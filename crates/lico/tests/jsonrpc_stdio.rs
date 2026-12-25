//! Desktop contract through the shipped executable, not a dispatcher mock.
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc,
    time::Duration,
};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};

fn private_dir(path: impl AsRef<std::path::Path>) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    builder.recursive(true).create(path)
}

fn private_write(
    path: impl AsRef<std::path::Path>,
    bytes: impl AsRef<[u8]>,
) -> std::io::Result<()> {
    let mut options = fs::OpenOptions::new();
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.create(true).write(true).truncate(true).open(path)?;
    // Git checkouts and pre-existing state documents may have a wider mode.
    #[cfg(unix)]
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    file.write_all(bytes.as_ref())
}

struct Home(PathBuf);

impl Home {
    fn new() -> Self {
        let home = Self::uninitialized();
        private_dir(home.0.join("selected")).unwrap();
        home
    }
    fn uninitialized() -> Self {
        let home = std::env::temp_dir().join(format!("licoup-test-{}", uuid::Uuid::new_v4()));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        builder.create(&home).unwrap();
        Self(home)
    }
    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_lico"));
        cmd.env("HOME", &self.0)
            .env("USERPROFILE", &self.0)
            .arg("--data-home")
            .arg(self.0.join("selected"))
            .env("LICOUP_HOME", self.0.join("unused-env"))
            .env("LICOUP_PORTABLE_DIR", self.0.join("unused"))
            .env_remove("LICOUP_CLIENT_PID")
            .env_remove("PRISM_RUN_LINEAGE")
            .env("LICOUP_PRISM_CALL_BUDGET", "invalid")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        cmd
    }
    fn cli(&self, args: &[&str], input: Option<&Value>) -> Value {
        let mut child = self.command().args(args).spawn().unwrap();
        if let Some(value) = input {
            writeln!(child.stdin.take().unwrap(), "{value}").unwrap();
        }
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "CLI failed for {args:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }
}
impl Drop for Home {
    fn drop(&mut self) {
        let _ = self
            .command()
            .args(["rpc", "conversation-host", "--stop"])
            .output();
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Session {
    child: Child,
    input: Option<ChildStdin>,
    output: mpsc::Receiver<Value>,
}
impl Session {
    fn new(home: &Home) -> Self {
        Self::spawn(home.command().args(["serve", "--stdio"]))
    }
    fn spawn(command: &mut Command) -> Self {
        let mut child = command.spawn().unwrap();
        let input = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, output) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let frame = serde_json::from_str(&line.unwrap()).expect("stdout is NDJSON");
                if tx.send(frame).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            input: Some(input),
            output,
        }
    }
    fn call(&mut self, id: Value, method: &str, params: Value) {
        writeln!(
            self.input.as_mut().unwrap(),
            "{}",
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
        )
        .unwrap();
    }
    fn next(&self) -> Value {
        let frame = self
            .output
            .recv_timeout(Duration::from_secs(15))
            .expect("response on open pipes");
        assert_eq!(frame["jsonrpc"], "2.0");
        frame
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(target_os = "macos")]
#[test]
fn offline_quota_catalog_and_scan_complete_on_fresh_home_and_clean_eof() {
    let home = Home::new();
    let root = home.0.canonicalize().unwrap();
    let data = root.join("selected");
    for dir in [&root, &data] {
        assert_eq!(
            fs::metadata(dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_lico"))
        .canonicalize()
        .unwrap();
    let mut cmd = Command::new("/usr/bin/sandbox-exec");
    cmd.env_clear().env("PATH","/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME",&root).env("TMPDIR",&root).env("LICOUP_HOME",&data).current_dir("/")
        .arg("-D").arg(format!("HELPER={}",binary.display()))
        .args(["-p",concat!(
            "(version 1)(allow default)(deny network*)",
            "(allow network* (local unix-socket) (remote unix-socket))",
            "(deny file-read-data file-write* (subpath \"/Users\"))",
            "(allow file-read* (literal (param \"HELPER\")))",
            "(deny process-exec)(allow process-exec (literal (param \"HELPER\")) (subpath \"/usr/bin\") (subpath \"/bin\"))"
        )])
        .arg(binary).args(["serve","--stdio"]).stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut session = Session::spawn(&mut cmd);
    session.call(
        json!(1),
        "cli.execute",
        json!({"args":["provider-quota","snapshot","--json"]}),
    );
    session.call(
        json!(2),
        "cli.execute",
        json!({"args":["targets","catalog","--json"]}),
    );
    session.call(json!(3), "targets.scan", json!({}));
    let mut replies = [session.next(), session.next(), session.next()];
    replies.sort_by_key(|reply| reply["id"].as_u64().unwrap());
    assert_eq!(replies[0]["id"], 1);
    assert!(replies[0].get("error").is_none());
    let quota = &replies[0]["result"];
    assert_eq!(quota["exitCode"], 0);
    let snapshots = quota["json"]["snapshots"].as_array().unwrap();
    assert!(
        snapshots
            .iter()
            .any(|s| s["provider"] == "codex" && s["status"] == "unavailable")
    );
    // In v0.6.0, non-conversation domain prefixes over `serve --stdio` are
    // strictly isolated with `domain_channel_isolated`.
    assert_eq!(replies[1]["id"], 2);
    assert_eq!(
        replies[1]["error"]["data"]["code"],
        "domain_channel_isolated"
    );
    assert_eq!(replies[2]["id"], 3);
    assert_eq!(replies[2]["result"]["ok"], true);
    assert!(!root.join(".codex").exists());
    drop(session.input.take());
    assert!(matches!(
        session.output.recv_timeout(Duration::from_secs(5)),
        Err(mpsc::RecvTimeoutError::Disconnected)
    ));
    assert!(session.child.wait().unwrap().success());
}

mod dynamic_room {
    use super::*;
    use std::path::Path;

    fn rpc(session: &mut Session, params: Value) -> Value {
        let action = params["action"].clone();
        session.call(json!("room"), "client.conversation.execute", params);
        let frame = session.next();
        assert_eq!(frame["id"], "room", "{frame}");
        assert!(frame["result"].is_object(), "{action}: {frame}");
        frame["result"].clone()
    }

    fn execute(session: &mut Session, params: Value) -> Value {
        let reply = rpc(session, params);
        assert_eq!(reply["ok"], true, "{reply}");
        reply["result"].clone()
    }

    fn cli_reply(home: &Home, params: &Value) -> Value {
        home.cli(
            &["conversation", "execute", "--stdin-json", "true", "--json"],
            Some(params),
        )
    }

    fn cli(home: &Home, params: &Value) -> Value {
        let reply = cli_reply(home, params);
        assert_eq!(reply["ok"], true, "{reply}");
        reply["result"].clone()
    }

    fn room(session: &mut Session) -> Value {
        execute(
            session,
            json!({
                "action":"conversation.create","title":"Local room",
                "owner":{"id":"human:local","kind":"human","displayName":"Owner"},
                "members":[{"principal":{"id":"agent:codex","kind":"agent","agentId":"codex","displayName":"Codex"}}]
            }),
        )
    }

    fn room_for_cli_reopen(session: &mut Session) -> Value {
        // A fresh CLI may adopt an active room into an empty reserved group.
        // Keep both identities stable across the independent process opens.
        execute(
            session,
            json!({"action":"conversation.room.blackboard.patch",
            "conversationId":"lico-group-default","key":"bootstrap","content":"reserved"}),
        );
        room(session)
    }

    fn member(room: &Value, kind: &str) -> Value {
        room["memberships"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["principal"]["kind"] == kind)
            .unwrap()["id"]
            .clone()
    }

    fn metadata(event: &Value) -> Value {
        assert_eq!(event["parts"][0]["kind"], "metadata");
        serde_json::from_str(event["parts"][0]["content"].as_str().unwrap()).unwrap()
    }

    fn designate(session: &mut Session, created: &Value) {
        execute(
            session,
            json!({
                "action":"conversation.assistant.set","conversationId":created["id"],
                "membershipId":member(created,"agent"),"ownerMembershipId":member(created,"human"),
                "expectedRevision":created["revision"]
            }),
        );
    }

    #[test]
    fn roster_projects_vendor_cache_separately_from_portable_data_and_exposes_domain_errors() {
        let home = Home::new();
        let cache = home.0.join(".codex");
        private_dir(&cache).unwrap();
        private_write(cache.join("models_cache.json"),json!({"models":[
            {"slug":"gpt-6-luna","visibility":"list","supported_reasoning_levels":[{"effort":"high"},{"effort":"max"}]},
            {"slug":"gpt-6-astra","visibility":"list","supported_reasoning_levels":[{"effort":"high"}]}
        ]}).to_string()).unwrap();
        let devin = home.0.join(".local/share/devin");
        private_dir(&devin).unwrap();
        private_write(devin.join("credentials.toml"), []).unwrap();
        let config = home.0.join(".config/opencode");
        private_dir(&config).unwrap();
        private_write(
            config.join("opencode.jsonc"),
            json!({"provider":{"example":{"models":{"fixture":{}}}}}).to_string(),
        )
        .unwrap();
        let mut session = Session::new(&home);
        let roster = execute(
            &mut session,
            json!({"action":"conversation.room.roster","refreshModels":false}),
        );
        let specialist = |id: &str| {
            roster["specialists"]
                .as_array()
                .unwrap()
                .iter()
                .find(|s| s["agentId"] == id)
                .unwrap()
        };
        let models = specialist("codex")["models"].as_array().unwrap();
        assert!(models.iter().any(|m| {
            m["id"] == "gpt-6-luna"
                && m["reasoningEfforts"]
                    .as_array()
                    .is_some_and(|values| values.contains(&json!("max")))
        }));
        assert!(models.iter().any(|m| m["id"] == "gpt-6-astra"));
        assert_eq!(specialist("devin")["configured"], true);
        assert_eq!(specialist("devin")["status"], "configured");
        assert_eq!(specialist("devin")["models"], json!([]));
        assert!(
            specialist("opencode")["models"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["id"] == "example/fixture")
        );
        let missing = json!({"action":"conversation.get","conversationId":"room:absent"});
        session.call(json!(5), "client.conversation.execute", missing.clone());
        let failure = session.next();
        assert_eq!(
            failure["error"]["message"], "conversation_not_found",
            "{failure}"
        );
        assert_eq!(failure["error"]["data"]["reason"], "conversation_not_found");
        let cli_failure = home.cli(
            &["conversation", "execute", "--stdin-json", "true", "--json"],
            Some(&missing),
        );
        assert_eq!(cli_failure["error"]["message"], "conversation_not_found");
        let invalid = rpc(
            &mut session,
            json!({"action":"conversation.room.roster","refreshModels":"true"}),
        );
        assert_eq!(invalid["error"]["message"], "invalid_request");
    }

    #[test]
    fn cached_roster_and_target_only_admission_work_on_both_transports() {
        let home = Home::new();
        let mut session = Session::spawn(
            home.command()
                .env("PATH", &home.0)
                .args(["serve", "--stdio"]),
        );
        let created = room(&mut session);
        let id = &created["id"];
        let roster = json!({"action":"conversation.room.roster","conversationId":id});
        assert_eq!(
            execute(&mut session, roster.clone())["quotaSnapshots"],
            json!([])
        );
        let root = home.0.join("selected/client-state");
        let seed = |name: &str, items: Value| {
            private_write(
                root.join(format!("{name}.json")),
                json!({"collection":name,"items":items,"schemaVersion":"v1"}).to_string(),
            )
            .unwrap();
        };
        seed("targets", json!([{"target":"codex"}]));
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(root.join("targets.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        seed(
            "target-discovery-cache",
            json!([{"schemaVersion":"licoup.target-discovery-cache.v1","target":"codex","scanSource":"manual","runtimeReady":false,"cachedAtEpochSeconds":1,
            "modelCatalog":{"models":[{"name":"gpt-6.3-astra"},"mini","ordinary",{"name":"obsolete","source":"builtin-fallback"},"default"]}}]),
        );
        seed(
            "provider-quota-snapshots",
            json!([{"provider":"codex","schemaVersion":"v0.0.1:provider-quota-snapshots-1",
            "snapshot":{"agentId":"codex","provider":"codex","windows":[{"label":"hour","usedPercent":21.0}],
            "status":"live","capturedAt":"2020-01-01T00:00:00Z","staleAfterSeconds":3600}}]),
        );
        let cached = execute(&mut session, roster.clone());
        assert_eq!(cached["schemaVersion"], "licoup.dynamic-room.roster.v1");
        let codex = cached["specialists"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["agentId"] == "codex")
            .unwrap();
        assert_eq!(
            codex["models"],
            json!([
            {"id":"gpt-6.3-astra","tier":"heavy","sandboxOptional":true},
            {"id":"mini","tier":"scout","sandboxOptional":true},
            {"id":"ordinary","tier":"specialist","sandboxOptional":true}])
        );
        assert_eq!(codex["quotaSnapshot"]["windows"][0]["usedPercent"], 21.0);
        assert_eq!(codex["quotaSnapshot"]["status"], "stale");
        let vendor = home.0.join(".codex");
        private_dir(&vendor).unwrap();
        let cache = vendor.join("models_cache.json");
        let refresh = |session: &mut Session| {
            let roster = execute(
                session,
                json!({"action":"conversation.room.roster","refreshModels":true}),
            );
            roster["specialists"]
                .as_array()
                .unwrap()
                .iter()
                .find(|s| s["agentId"] == "codex")
                .unwrap()["models"]
                .clone()
        };
        private_write(
            &cache,
            json!({"models":[{"slug":"fresh","visibility":"list"}]}).to_string(),
        )
        .unwrap();
        let fresh = refresh(&mut session);
        assert_eq!(fresh.as_array().unwrap().len(), 1);
        assert_eq!(fresh[0]["id"], "fresh");
        private_write(&cache, r#"{"models":[]}"#).unwrap();
        assert_eq!(refresh(&mut session), json!([]));
        let mut admit = json!({"action":"conversation.subagent.admit","conversationId":id,"callerMembershipId":member(&created,"agent"),"agentId":"opencode","preferredModel":"flash","workingDirectory":"relative"});
        assert_eq!(
            rpc(&mut session, admit.clone())["error"]["code"],
            "invalid_working_directory"
        );
        assert_eq!(
            execute(
                &mut session,
                json!({"action":"conversation.get","conversationId":id})
            )["memberships"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        admit["workingDirectory"] = json!(home.0);
        let seat = execute(&mut session, admit.clone());
        assert_eq!(execute(&mut session, admit.clone()), seat);
        let target = &seat["membershipId"];
        admit["callerMembershipId"] = target.clone();
        admit["agentId"] = json!("pi");
        assert_eq!(
            rpc(&mut session, admit)["error"]["code"],
            "subagent_caller_invalid"
        );
        let settings = execute(
            &mut session,
            json!({"action":"conversation.subagent.target","conversationId":id,"membershipId":target}),
        );
        assert_eq!(settings["preferredModel"], "flash");
        assert_eq!(settings["workingDirectory"], json!(home.0));
        execute(
            &mut session,
            json!({"action":"conversation.subagent.binding.set","conversationId":id,"membershipId":target,"runtimeSessionId":"fixture-session"}),
        );
        let binding = execute(
            &mut session,
            json!({"action":"conversation.subagent.binding.get","conversationId":id,"membershipId":target}),
        );
        assert_eq!(binding["runtimeSessionId"], "fixture-session");
        assert_eq!(binding["workingDirectory"], json!(home.0));
        execute(
            &mut session,
            json!({"action":"conversation.subagent.binding.set","conversationId":id,"membershipId":target,"workingDirectory":home.0.join("other")}),
        );
        let moved = execute(
            &mut session,
            json!({"action":"conversation.subagent.binding.get","conversationId":id,"membershipId":target}),
        );
        assert_eq!(moved["runtimeSessionId"], "");
        assert_eq!(moved["workingDirectory"], json!(home.0.join("other")));
        drop(session);
        assert_eq!(
            cli(&home, &roster)["quotaSnapshots"],
            cached["quotaSnapshots"]
        );
    }

    #[test]
    fn summons_store_correlated_localizable_events_and_only_selected_context() {
        let home = Home::new();
        let mut session = Session::new(&home);
        let created = room_for_cli_reopen(&mut session);
        let id = &created["id"];
        let posted = execute(
            &mut session,
            json!({"action":"conversation.message.post","conversationId":id,"authorMembershipId":member(&created,"human"),"content":"selected text"}),
        );
        let source = &posted["event"]["id"];
        let mut request = json!({"action":"conversation.room.summon","conversationId":id,"agentId":"codex","model":"GPT-6.3-ASTRA","posture":"workcard","prompt":"Review","dryRun":true});
        assert_eq!(execute(&mut session, request.clone())["ok"], true);
        request["readOnly"] = json!(true);
        assert_eq!(execute(&mut session, request.clone())["ok"], true);
        request["agentId"] = json!("opencode");
        request["readOnly"] = json!(false);
        request["model"] = json!("flash");
        request["sourceEventIds"] = json!(["event:missing"]);
        assert_eq!(
            rpc(&mut session, request.clone())["error"]["code"],
            "conversation_event_not_found"
        );
        request["sourceEventIds"] = json!([source]);
        for posture in ["backstage", "workcard", "speech"] {
            request["posture"] = json!(posture);
            let result = execute(&mut session, request.clone());
            let page = execute(
                &mut session,
                json!({"action":"conversation.events.page","conversationId":id,"latest":true}),
            );
            let events: Vec<_> = page["events"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|e| e["correlationId"] == result["summonId"])
                .collect();
            assert_eq!(events.len(), 2);
            assert_eq!(events[0]["kind"], "availability");
            assert_eq!(
                events[1]["kind"],
                if posture == "backstage" {
                    "availability"
                } else {
                    "message"
                }
            );
            assert_eq!(result["runId"], result["summonId"]);
            let mut expected = json!({"kind":"dynamic-room.summon","summonId":result["summonId"],"runId":result["runId"],"membershipId":result["membershipId"],"agentId":"opencode","displayName":"OpenCode","posture":posture,"model":"flash","sourceEventIds":[source],"sandboxId":null});
            assert_eq!(metadata(events[0]), expected);
            expected.as_object_mut().unwrap().remove("sourceEventIds");
            expected["kind"] = json!("dynamic-room.specialist-turn");
            expected["ok"] = json!(true);
            expected["failure"] = Value::Null;
            expected["escalation"] = Value::Null;
            expected["changedFiles"] = json!([]);
            expected["diffStat"] = json!("");
            assert_eq!(metadata(events[1]), expected);
            if posture == "backstage" {
                assert!(
                    events
                        .iter()
                        .all(|e| e["parts"].as_array().unwrap().len() == 1)
                );
            } else {
                assert!(
                    events[0]["parts"][1]["content"]
                        .as_str()
                        .unwrap()
                        .starts_with("The assistant invited OpenCode")
                );
                assert_eq!(events[1]["parts"][1]["content"], result["output"]);
            }
        }
        let failed = execute(
            &mut session,
            json!({"action":"conversation.room.summon","agentId":"no-such-agent","conversationId":id,"prompt":"Review","posture":"speech"}),
        );
        assert_eq!(failed["ok"], false);
        assert_eq!(failed["failure"]["code"], "summon_dispatch_rejected");
        let page = execute(
            &mut session,
            json!({"action":"conversation.events.page","conversationId":id,"latest":true}),
        );
        let failure_event = page["events"].as_array().unwrap().last().unwrap();
        assert_eq!(metadata(failure_event)["failure"], failed["failure"]);
        assert_eq!(failure_event["parts"][2]["kind"], "diagnostic");
        drop(session);
        assert_eq!(cli(&home, &request)["posture"], "speech");
    }

    fn mcp(home: &Home, room: &Value) -> Session {
        mcp_with_lineage(home, room, None)
    }

    fn mcp_with_lineage(home: &Home, room: &Value, lineage: Option<&str>) -> Session {
        let mut command = home.command();
        if let Some(lineage) = lineage {
            command.env("PRISM_RUN_LINEAGE", lineage);
        }
        command
            .args(["mcp", "stdio", "--caller", "codex"])
            .env("LICOUP_MCP_CALLER_PROVIDER", "codex")
            .env("LICOUP_MCP_CONVERSATION_ID", room["id"].as_str().unwrap())
            .env(
                "LICOUP_MCP_MEMBERSHIP_ID",
                member(room, "agent").as_str().unwrap(),
            )
            .env_remove("LICOUP_MCP_PARENT_DISPATCH_ID");
        let mut client = Session::spawn(&mut command);
        client.call(json!(1),"initialize",json!({"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"fixture","version":"1"}}));
        assert_eq!(client.next()["result"]["protocolVersion"], "2025-06-18");
        writeln!(
            client.input.as_mut().unwrap(),
            "{}",
            json!({"jsonrpc":"2.0","method":"notifications/initialized"})
        )
        .unwrap();
        client
    }

    fn mcp_frame(client: &mut Session, name: &str, args: Value) -> Value {
        client.call(
            json!(3),
            "tools/call",
            json!({"name":name,"arguments":args}),
        );
        let frame = client.next();
        assert_eq!(frame["id"], 3, "{frame}");
        frame
    }

    fn mcp_reject(client: &mut Session, name: &str, args: Value) {
        let frame = mcp_frame(client, name, args);
        assert!(
            frame["error"].is_object() || frame["result"]["isError"] == true,
            "{frame}"
        );
    }

    fn mcp_call(client: &mut Session, name: &str, args: Value) -> Value {
        let frame = mcp_frame(client, name, args);
        let result = &frame["result"];
        if let Some(value) = result.get("structuredContent") {
            return value.clone();
        }
        if let Some(text) = result["content"][0]["text"].as_str() {
            return serde_json::from_str(text).unwrap();
        }
        panic!("missing MCP result: {frame}");
    }

    #[test]
    fn blackboard_scope_authority_revisions_reset_and_mention_metadata_cross_transports() {
        let home = Home::new();
        let mut session = Session::new(&home);
        let created = room(&mut session);
        let id = &created["id"];
        let owner = member(&created, "human");
        let agent = member(&created, "agent");
        let mut client = mcp(&home, &created);
        let read = json!({"action":"conversation.room.blackboard.read","conversationId":id});
        let empty = execute(&mut session, read.clone());
        assert_eq!(
            empty,
            json!({"conversationId":id,"revision":0,"content":"","sections":[],"updatedByMembershipId":null,"updatedAtUnixMs":null})
        );
        assert_eq!(cli(&home, &read), empty);
        assert_eq!(
            mcp_call(
                &mut client,
                "lico_prism_blackboard_read",
                json!({"conversationId":id})
            ),
            empty
        );
        let denied = mcp_call(
            &mut client,
            "lico_prism_blackboard_write",
            json!({"conversationId":id,"content":"denied","authorMembershipId":owner}),
        );
        assert_eq!(denied["reasonCode"], "assistant_membership_not_authorized");
        let mismatch = mcp_call(
            &mut client,
            "lico_prism_blackboard_read",
            json!({"conversationId":"lico-group-default"}),
        );
        assert_eq!(mismatch["isError"], true);
        designate(&mut session, &created);
        let write = |text: &str| json!({"action":"conversation.room.blackboard.write","conversationId":id,"content":text,"expectedRevision":0,"authorMembershipId":owner});
        assert_eq!(
            rpc(&mut session, write(&"é".repeat(16385)))["error"]["code"],
            "blackboard_too_large"
        );
        let oversized = mcp_call(
            &mut client,
            "lico_prism_blackboard_write",
            json!({"conversationId":id,"content":"é".repeat(16385)}),
        );
        assert_eq!(oversized["reasonCode"], "blackboard_too_large");
        assert_eq!(
            rpc(&mut session, write("bad\0content"))["error"]["code"],
            "invalid_request"
        );
        assert_eq!(
            rpc(
                &mut session,
                json!({"action":"conversation.room.blackboard.write","conversationId":id})
            )["error"]["code"],
            "invalid_request"
        );
        let full = execute(&mut session, write(&"é".repeat(16384)));
        assert_eq!(full["revision"], 1);
        assert_eq!(full["updatedByMembershipId"], owner);
        assert!(full["updatedAtUnixMs"].as_i64().unwrap() > 0);
        let overflow = mcp_call(
            &mut client,
            "lico_prism_blackboard_patch",
            json!({"conversationId":id,"key":"a","content":"","expectedSectionRevision":0}),
        );
        assert_eq!(overflow["reasonCode"], "blackboard_too_large");
        assert_eq!(execute(&mut session, read.clone())["sections"], json!([]));
        assert_eq!(
            rpc(&mut session, write("stale"))["error"]["code"],
            "blackboard_revision_conflict"
        );
        let cleared = mcp_call(
            &mut client,
            "lico_prism_blackboard_write",
            json!({"conversationId":id,"clear":true,"expectedRevision":1,"authorMembershipId":owner}),
        );
        assert_eq!(cleared["ok"], true);
        assert_eq!(cleared["content"], "");
        assert_eq!(cleared["revision"], 2);
        assert_eq!(cleared["updatedByMembershipId"], agent);
        let written = mcp_call(
            &mut client,
            "lico_prism_blackboard_write",
            json!({"conversationId":id,"content":"on the board","expectedRevision":2}),
        );
        assert_eq!(written["revision"], 3);
        assert_eq!(cli(&home, &read)["content"], "on the board");
        let posted = execute(
            &mut session,
            json!({"action":"conversation.message.post","conversationId":id,"authorMembershipId":owner,"content":"question",
            "mentions":[{"agentId":"pi","displayName":"Pi","model":"fixture","reasoningEffort":"low"}]}),
        );
        let page = execute(
            &mut session,
            json!({"action":"conversation.events.page","conversationId":id,"latest":true}),
        );
        let event = page["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["id"] == posted["event"]["id"])
            .unwrap();
        assert_eq!(event["parts"][0]["content"], "question");
        let meta: Value =
            serde_json::from_str(event["parts"][1]["content"].as_str().unwrap()).unwrap();
        assert_eq!(meta["kind"], "dynamic-room.user-mentions");
        assert_eq!(meta["mentions"][0]["posture"], "speech");
        assert_eq!(meta["mentions"][0]["model"], "fixture");
        assert_eq!(
            execute(
                &mut session,
                json!({"action":"conversation.get","conversationId":id})
            )["assistantMembershipId"],
            agent
        );
        assert_eq!(
            execute(
                &mut session,
                json!({"action":"conversation.room.blackboard.write","conversationId":id,"content":""})
            )["revision"],
            4
        );
        assert_eq!(
            execute(
                &mut session,
                json!({"action":"conversation.room.blackboard.read","conversationId":"lico-group-default"})
            )["revision"],
            0
        );
    }

    #[test]
    fn section_cas_and_tombstones_are_shared_by_cli_rpc_and_scoped_mcp() {
        let home = Home::new();
        let mut session = Session::new(&home);
        let created = room(&mut session);
        let id = &created["id"];
        let mut client = mcp(&home, &created);
        let tool = "lico_prism_blackboard_patch";
        let update =
            json!({"conversationId":id,"key":"z","content":"changed","expectedSectionRevision":1});
        let denied = mcp_call(&mut client, tool, update.clone());
        assert_eq!(denied["reasonCode"], "assistant_membership_not_authorized");
        designate(&mut session, &created);
        let create = json!({"action":"conversation.room.blackboard.patch","conversationId":id,
            "key":"z","content":"initial","expectedSectionRevision":0});
        let first = cli(&home, &create);
        assert_eq!(first["revision"], 1);
        assert_eq!(
            first["sections"],
            json!([{"key":"z","content":"initial","revision":1}])
        );
        let second = execute(
            &mut session,
            json!({
                "action":"conversation.room.blackboard.patch","conversationId":id,
                "key":"a","content":"independent","expectedRevision":1,"expectedSectionRevision":0
            }),
        );
        assert_eq!(second["revision"], 2);
        let mut stale = update.clone();
        stale["expectedRevision"] = json!(1);
        assert_eq!(
            mcp_call(&mut client, tool, stale)["reasonCode"],
            "blackboard_revision_conflict"
        );
        let mut forged = update.clone();
        forged["authorMembershipId"] = member(&created, "human");
        mcp_reject(&mut client, tool, forged);
        let changed = mcp_call(&mut client, tool, update.clone());
        assert_eq!(changed["ok"], true);
        assert_eq!(changed["updatedByMembershipId"], member(&created, "agent"));
        assert_eq!(changed["revision"], 3);
        assert_eq!(
            changed["sections"],
            json!([
                {"key":"a","content":"independent","revision":2},
                {"key":"z","content":"changed","revision":3}
            ])
        );
        assert_eq!(
            mcp_call(&mut client, tool, update)["reasonCode"],
            "blackboard_section_conflict"
        );
        let removed = execute(
            &mut session,
            json!({
                "action":"conversation.room.blackboard.patch","conversationId":id,
                "key":"z","remove":true,"expectedRevision":3,"expectedSectionRevision":3
            }),
        );
        assert_eq!(
            removed["sections"][1],
            json!({"key":"z","content":null,"revision":4})
        );
        assert_eq!(
            cli_reply(&home, &create)["error"]["code"],
            "blackboard_section_conflict"
        );
        let clear = cli(
            &home,
            &json!({"action":"conversation.room.blackboard.write",
            "conversationId":id,"clear":true,"expectedRevision":4}),
        );
        assert_eq!(clear["revision"], 5);
        assert_eq!(
            clear["sections"],
            json!([
                {"key":"a","content":null,"revision":5},{"key":"z","content":null,"revision":4}
            ])
        );
        let read = json!({"action":"conversation.room.blackboard.read","conversationId":id});
        let board = execute(&mut session, read.clone());
        assert_eq!(board["sections"], clear["sections"]);
        assert_eq!(board, cli(&home, &read));
        assert_eq!(
            board,
            mcp_call(
                &mut client,
                "lico_prism_blackboard_read",
                json!({"conversationId":id})
            )
        );
    }

    fn completed_dry_run(session: &mut Session, id: &Value, receipt: &Value) -> Value {
        assert_eq!(receipt.as_object().unwrap().len(), 3, "{receipt}");
        for (field, prefix) in [("runId", "summon:"), ("sessionId", "prism:")] {
            let suffix = receipt[field]
                .as_str()
                .unwrap()
                .strip_prefix(prefix)
                .unwrap();
            assert_eq!(suffix.len(), 32);
            assert!(suffix.bytes().all(|b| b.is_ascii_hexdigit()));
        }
        assert!(receipt["seatId"].as_str().is_some_and(|s| !s.is_empty()));
        let request = json!({"action":"conversation.room.run.status","conversationId":id,"runId":receipt["runId"]});
        let start = std::time::Instant::now();
        loop {
            let status = execute(session, request.clone());
            for field in ["runId", "seatId", "sessionId"] {
                assert_eq!(status[field], receipt[field]);
            }
            for private in [
                "nativeSessionId",
                "nativeTurnId",
                "workingDirectory",
                "prismRunLineage",
                "privateResult",
                "nativeTree",
            ] {
                assert!(status.get(private).is_none(), "{private}");
            }
            if status["state"] == "completed" {
                assert_eq!(status["posture"], "workcard");
                assert!(status["eventId"].is_string());
                assert!(
                    status["updatedAtUnixMs"].as_i64().unwrap()
                        >= status["createdAtUnixMs"].as_i64().unwrap()
                );
                return status;
            }
            assert!(
                matches!(status["state"].as_str(), Some("queued" | "running")),
                "{status}"
            );
            assert!(start.elapsed() < Duration::from_secs(15), "{status}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn async_dry_runs_return_actor_scoped_idempotent_receipts_and_durable_status() {
        let home = Home::new();
        let mut request = json!({"action":"conversation.room.summon","conversationId":"room:offline",
            "agentId":"opencode","prompt":"Review","mode":"async","dryRun":true,"requestId":"review:1"});
        assert_eq!(
            cli_reply(&home, &request)["error"]["code"],
            "persistent_conversation_transport_required"
        );
        let mut session = Session::new(&home);
        let created = room_for_cli_reopen(&mut session);
        let id = &created["id"];
        request["conversationId"] = id.clone();
        designate(&mut session, &created);
        let owner = execute(&mut session, request.clone());
        assert_eq!(cli(&home, &request), owner);
        let status = completed_dry_run(&mut session, id, &owner);
        let status_request = json!({"action":"conversation.room.run.status","conversationId":id,"runId":owner["runId"]});
        assert_eq!(cli(&home, &status_request), status);
        let mut conflict = request.clone();
        conflict["prompt"] = json!("Different task");
        assert_eq!(
            rpc(&mut session, conflict)["error"]["code"],
            "prism_request_conflict"
        );

        let mut client = mcp(&home, &created);
        request.as_object_mut().unwrap().remove("action");
        let assistant = mcp_call(&mut client, "lico_prism_summon", request.clone());
        assert_eq!(
            mcp_call(&mut client, "lico_prism_summon", request.clone()),
            assistant
        );
        let assistant_status = completed_dry_run(&mut session, id, &assistant);
        assert_ne!(assistant["runId"], owner["runId"]);
        assert_ne!(assistant["sessionId"], owner["sessionId"]);
        assert_eq!(assistant["seatId"], owner["seatId"]);
        let args = json!({"conversationId":id,"runId":assistant["runId"]});
        assert_eq!(
            mcp_call(&mut client, "lico_prism_run_status", args),
            assistant_status
        );
        request["prompt"] = json!("Different task");
        assert_eq!(
            mcp_call(&mut client, "lico_prism_summon", request)["reasonCode"],
            "prism_request_conflict"
        );
        let page = execute(
            &mut session,
            json!({"action":"conversation.events.page","conversationId":id,"latest":true}),
        );
        for result in [&status, &assistant_status] {
            let events: Vec<_> = page["events"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|e| e["correlationId"] == result["runId"])
                .collect();
            assert_eq!(events.len(), 2);
            assert_eq!(events[1]["id"], result["eventId"]);
            for (event, kind) in events
                .into_iter()
                .zip(["dynamic-room.summon", "dynamic-room.specialist-turn"])
            {
                let meta = metadata(event);
                assert_eq!(meta["kind"], kind);
                assert_eq!(meta["runId"], result["runId"]);
                assert_eq!(meta["summonId"], result["runId"]);
                assert_eq!(meta["membershipId"], result["seatId"]);
            }
        }
    }

    #[test]
    fn dry_run_context_is_unavailable_and_forged_scope_does_not_grant_access() {
        let home = Home::new();
        let mut session = Session::new(&home);
        let created = room_for_cli_reopen(&mut session);
        designate(&mut session, &created);
        let id = &created["id"];
        let mut client = mcp(&home, &created);
        let mut summon = json!({"action":"conversation.room.summon","conversationId":id,
            "agentId":"opencode","prompt":"Review","mode":"async","dryRun":true});
        let receipt = cli(&home, &summon);
        completed_dry_run(&mut session, id, &receipt);
        let args = json!({"conversationId":id,"runId":receipt["runId"]});
        let mut tree = args.clone();
        tree["includeTree"] = json!(true);
        assert_eq!(
            mcp_call(&mut client, "lico_prism_run_status", tree.clone())["nativeTree"],
            json!({"coverage":"unavailable","revision":"unavailable","nodes":[]})
        );
        tree["cursor"] = json!("forged");
        assert_eq!(
            mcp_call(&mut client, "lico_prism_run_status", tree)["reasonCode"],
            "prism_cursor_stale"
        );
        let mut unknown = json!({"conversationId":id,"runId":"summon:absent"});
        assert_eq!(
            mcp_call(&mut client, "lico_prism_run_status", unknown.clone())["reasonCode"],
            "prism_scope_denied"
        );
        unknown["action"] = json!("conversation.room.run.status");
        assert_eq!(
            rpc(&mut session, unknown)["error"]["code"],
            "prism_run_not_found"
        );
        for operation in ["search", "slice"] {
            let mut params = args.clone();
            if operation == "search" {
                params["query"] = json!("Review");
            }
            let tool = format!("lico_prism_context_{operation}");
            assert_eq!(
                mcp_call(&mut client, &tool, params.clone())["reasonCode"],
                "prism_context_unavailable"
            );
            params["action"] = json!(format!("conversation.room.context.{operation}"));
            let reply = rpc(&mut session, params.clone());
            assert_eq!(reply["error"]["code"], "prism_context_unavailable");
            assert_eq!(cli_reply(&home, &params), reply);
            params["nodeId"] = json!("unknown:node");
            assert_eq!(
                rpc(&mut session, params)["error"]["code"],
                "prism_scope_denied"
            );
        }
        let mut forged = args.clone();
        forged["prismRunLineage"] = receipt["sessionId"].clone();
        mcp_reject(&mut client, "lico_prism_run_status", forged.clone());
        forged["action"] = json!("conversation.room.run.status");
        assert_eq!(
            rpc(&mut session, forged)["error"]["code"],
            "invalid_request"
        );
        let mut other = mcp_with_lineage(&home, &created, receipt["sessionId"].as_str());
        assert_eq!(
            mcp_call(&mut other, "lico_prism_run_status", args)["reasonCode"],
            "prism_scope_denied"
        );
        assert_eq!(
            mcp_call(
                &mut other,
                "lico_prism_blackboard_patch",
                json!({"conversationId":id,"key":format!("run:{}",receipt["runId"].as_str().unwrap()),"content":"forged"})
            )["reasonCode"],
            "prism_scope_denied"
        );
        summon["contextRefs"] = json!([receipt["sessionId"]]);
        assert_eq!(
            rpc(&mut session, summon)["error"]["code"],
            "prism_scope_denied"
        );
        let board = execute(
            &mut session,
            json!({"action":"conversation.room.blackboard.read","conversationId":id}),
        );
        assert_eq!(board["revision"], 0);
        assert_eq!(board["sections"], json!([]));
    }

    #[test]
    fn prism_reopen_reconciles_old_manifest_and_resets_canonical_room_in_place() {
        let home = Home::new();
        let mut session = Session::new(&home);
        let created = execute(
            &mut session,
            json!({"action":"conversation.create","title":"Prism project","isGroup":true,
            "owner":{"id":"human:local","kind":"human","displayName":"Owner"},
            "members":[{"principal":{"id":"agent:codex","kind":"agent","agentId":"codex","displayName":"Codex"}}]}),
        );
        let source = &created["id"];
        execute(
            &mut session,
            json!({"action":"conversation.message.post","conversationId":source,"authorMembershipId":member(&created,"human"),"content":"preserved","mentions":[{"agentId":"codex"}]}),
        );
        execute(
            &mut session,
            json!({"action":"conversation.room.blackboard.write","conversationId":source,"content":"shared"}),
        );
        let patched = execute(
            &mut session,
            json!({
                "action":"conversation.room.blackboard.patch","conversationId":source,
                "key":"plan","content":"kept","expectedRevision":1,"expectedSectionRevision":0
            }),
        );
        assert_eq!(
            patched["sections"],
            json!([{"key":"plan","content":"kept","revision":2}])
        );
        let folder = home
            .0
            .join("selected/sandboxes")
            .join(uuid::Uuid::new_v4().simple().to_string());
        private_dir(&folder).unwrap();
        let path = folder.join("manifest.json");
        private_write(
            &path,
            json!({"conversationId":source,"extra":42}).to_string(),
        )
        .unwrap();
        drop(session);
        assert!(
            home.command()
                .args(["rpc", "conversation-host", "--stop"])
                .status()
                .unwrap()
                .success()
        );
        let mut session = Session::new(&home);
        let active = execute(&mut session, json!({"action":"conversation.list"}));
        assert_eq!(active.as_array().unwrap().len(), 1);
        assert_eq!(active[0]["title"], "Prism");
        let id = &active[0]["id"];
        assert_eq!(id, "lico-group-default");
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(path).unwrap()).unwrap(),
            json!({"conversationId":id,"extra":42})
        );
        let read = json!({"action":"conversation.room.blackboard.read","conversationId":id});
        let adopted = execute(&mut session, read.clone());
        assert_eq!(adopted["content"], "shared");
        assert_eq!(adopted["sections"], patched["sections"]);
        execute(
            &mut session,
            json!({"action":"conversation.archive","conversationId":id,"archived":true,"reopen":true}),
        );
        assert_eq!(
            execute(&mut session, read),
            json!({
                "conversationId":id,"revision":0,"content":"","sections":[],
                "updatedByMembershipId":null,"updatedAtUnixMs":null
            })
        );
        assert_eq!(
            execute(
                &mut session,
                json!({"action":"conversation.get","conversationId":id})
            )["title"],
            "Prism"
        );
    }

    #[test]
    fn prism_catalog_and_scoped_assistant_tools_match_cli_and_rpc() {
        let home = Home::new();
        let mut rpc_session = Session::new(&home);
        let created = room(&mut rpc_session);
        let id = &created["id"];
        let request = json!({"action":"conversation.room.capabilities"});
        let catalog = execute(&mut rpc_session, request.clone());
        assert_eq!(catalog, cli(&home, &request));
        assert_eq!(catalog.as_object().unwrap().len(), 2);
        assert_eq!(catalog["schema"], "flr.catalog.v1");
        let mut client = mcp(&home, &created);
        client.call(json!(2), "tools/list", json!({}));
        let list = client.next();
        let entries = list["result"]["tools"].as_array().unwrap();
        let tools = catalog["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 17);
        assert_eq!(
            tools.iter().filter(|tool| tool["effect"] == false).count(),
            8
        );
        assert_eq!(
            tools[0]["inputSchema"]["properties"]["refreshModels"]["type"],
            "boolean"
        );
        assert_eq!(
            tools[1]["inputSchema"]["properties"]["freshSession"]["type"],
            "boolean"
        );
        assert_eq!(entries.len(), 22);
        let inspect_fields = &tools[4]["inputSchema"]["properties"];
        for key in ["verifyCommand", "verifyArgs"] {
            assert!(inspect_fields.get(key).is_none());
            assert!(tools[5]["inputSchema"]["properties"][key].is_object());
        }
        for ((tool, entry), expected) in tools.iter().zip(&entries[5..]).zip([
            "roster",
            "summon",
            "run_status",
            "sandbox_prepare",
            "sandbox_inspect",
            "sandbox_verify",
            "sandbox_promote",
            "sandbox_discard",
            "blackboard_read",
            "blackboard_write",
            "blackboard_patch",
            "context_search",
            "context_slice",
            "runs_list",
            "wait",
            "run_cancel",
            "run_approve",
        ]) {
            let name = format!("lico_prism_{expected}");
            assert_eq!(tool["name"], name);
            assert_eq!(tool.as_object().unwrap().len(), 5);
            assert_eq!(
                tool["effect"],
                !matches!(
                    expected,
                    "roster"
                        | "blackboard_read"
                        | "run_status"
                        | "sandbox_inspect"
                        | "context_search"
                        | "context_slice"
                        | "runs_list"
                        | "wait"
                )
            );
            assert_eq!(tool["control"], false);
            assert_eq!(tool["inputSchema"]["additionalProperties"], false);
            assert_eq!(entry["name"], name);
            assert_eq!(entry["inputSchema"], tool["inputSchema"]);
            assert_eq!(entry["description"], tool["description"]);
        }
        let summon = json!({"conversationId":id,"agentId":"opencode","prompt":"Review","permissionMode":"default","model":"astra","dryRun":true});
        let denied = mcp_call(&mut client, "lico_prism_summon", summon.clone());
        assert_eq!(
            denied["reasonCode"], "assistant_membership_not_authorized",
            "{denied}"
        );
        designate(&mut rpc_session, &created);
        let cache = home.0.join(".codex");
        private_dir(&cache).unwrap();
        let models = (0..1000)
            .map(|n| json!({"slug":format!("gpt-fixture-{n}"),"visibility":"list"}))
            .collect::<Vec<_>>();
        private_write(
            cache.join("models_cache.json"),
            json!({"models":models}).to_string(),
        )
        .unwrap();
        let roster = mcp_call(
            &mut client,
            "lico_prism_roster",
            json!({"refreshModels":false}),
        );
        let codex = roster["specialists"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["agentId"] == "codex")
            .unwrap();
        assert_eq!(codex["models"].as_array().unwrap().len(), 1000);
        assert_eq!(
            roster["schemaVersion"], "licoup.dynamic-room.roster.v1",
            "{roster}"
        );
        let answer = mcp_call(&mut client, "lico_prism_summon", summon);
        assert_eq!(answer["ok"], true, "{answer}");
        assert!(answer.get("sessionId").is_none());
        assert_eq!(answer["model"], "astra");
        let malformed = json!({"sourceEventIds":[1],"conversationId":id,"prompt":"Review","agentId":"pi","dryRun":true});
        mcp_reject(&mut client, "lico_prism_summon", malformed.clone());
        let mut bad = malformed;
        bad["action"] = json!("conversation.room.summon");
        assert_eq!(
            rpc(&mut rpc_session, bad)["error"]["code"],
            "invalid_request"
        );
        let repo = home.0.join("workspace");
        private_dir(&repo).unwrap();
        git(&repo, &["init"]);
        private_write(repo.join("file"), "before\n").unwrap();
        git(&repo, &["add", "file"]);
        git(&repo, &["commit", "--no-gpg-sign", "-m", "Initial fixture"]);
        let prepared = mcp_call(
            &mut client,
            "lico_prism_sandbox_prepare",
            json!({"sourceDirectory":repo,"allowedPaths":["file"]}),
        );
        assert!(prepared.get("workingDirectory").is_none());
        let sid = prepared["sandboxId"].as_str().expect("prepared sandbox");
        let empty = mcp_call(
            &mut client,
            "lico_prism_sandbox_promote",
            json!({"sandboxId":sid}),
        );
        assert_eq!(empty["reasonCode"], "sandbox_empty_diff", "{empty}");
        let tree = home.0.join("selected/sandboxes").join(sid).join("worktree");
        private_write(tree.join("file"), "after\n").unwrap();
        let manifest = tree.parent().unwrap().join("manifest.json");
        let before = fs::read(&manifest).unwrap();
        let verify = json!({"sandboxId":sid,"verifyArgs":["git","diff","--check"]});
        mcp_reject(&mut client, "lico_prism_sandbox_inspect", verify.clone());
        mcp_reject(
            &mut client,
            "lico_prism_sandbox_inspect",
            json!({"sandboxId":sid,"verifyCommand":["git","diff","--check"]}),
        );
        let inspect = mcp_call(
            &mut client,
            "lico_prism_sandbox_inspect",
            json!({"sandboxId":sid}),
        );
        assert!(inspect.get("verification").is_none());
        assert_eq!(inspect["changedFiles"], json!(["file"]));
        assert_eq!(fs::read(&manifest).unwrap(), before);
        let verified = mcp_call(&mut client, "lico_prism_sandbox_verify", verify);
        assert_eq!(verified["verification"]["ok"], true, "{verified}");
        assert_eq!(verified["changedFiles"], inspect["changedFiles"]);
        assert_ne!(fs::read(&manifest).unwrap(), before);
        let result = mcp_call(
            &mut client,
            "lico_prism_sandbox_promote",
            json!({"sandboxId":sid}),
        );
        assert_eq!(result["promotedFiles"], json!(["file"]));
        assert_eq!(fs::read(repo.join("file")).unwrap(), b"after\n");
        assert_eq!(
            mcp_call(
                &mut client,
                "lico_prism_sandbox_discard",
                json!({"sandboxId":sid})
            )["ok"],
            true
        );
        assert!(!tree.exists());
    }

    fn git(repo: &Path, args: &[&str]) -> Vec<u8> {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?} failed");
        out.stdout
    }

    #[test]
    fn dirty_snapshot_scope_verification_binary_promotion_and_discard() {
        let home = Home::new();
        let repo = home.0.join("repo");
        private_dir(repo.join("src")).unwrap();
        git(&repo, &["init"]);
        private_write(repo.join(".gitignore"), "ignored\n").unwrap();
        private_write(repo.join("src/file"), "initial\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "--no-gpg-sign", "-m", "Initial fixture"]);
        private_write(repo.join("src/file"), "staged\n").unwrap();
        git(&repo, &["add", "src/file"]);
        private_write(repo.join("src/file"), "dirty\n").unwrap();
        private_write(repo.join("src/untracked"), "local\n").unwrap();
        private_write(repo.join("ignored"), "ignored\n").unwrap();
        let index = git(&repo, &["diff", "--cached"]);
        let mut session = Session::new(&home);
        let created = room_for_cli_reopen(&mut session);
        let id = &created["id"];
        let prepared = execute(
            &mut session,
            json!({"action":"conversation.room.sandbox.prepare","sourceDirectory":repo,"allowedPaths":["src"],"conversationId":id,"specialist":"codex"}),
        );
        let sid = &prepared["sandboxId"];
        let inventory = execute(
            &mut session,
            json!({"action":"conversation.room.roster","conversationId":id}),
        );
        assert_eq!(inventory["sandboxes"][0]["sandboxId"], *sid);
        let tree = Path::new(prepared["workingDirectory"].as_str().unwrap());
        assert!(tree.starts_with(home.0.canonicalize().unwrap().join("selected/sandboxes")));
        assert_eq!(fs::read(tree.join("src/file")).unwrap(), b"dirty\n");
        assert_eq!(fs::read(tree.join("src/untracked")).unwrap(), b"local\n");
        assert!(!tree.join("ignored").exists());
        let promote = json!({"action":"conversation.room.sandbox.promote","sandboxId":sid});
        let inspect = json!({"action":"conversation.room.sandbox.inspect","sandboxId":sid});
        assert_eq!(
            rpc(&mut session, promote.clone())["error"]["code"],
            "sandbox_empty_diff"
        );
        private_write(tree.join("outside"), "no").unwrap();
        let bad = execute(&mut session, inspect.clone());
        assert_eq!(bad["scopeViolations"], json!(["out_of_scope:outside"]));
        let blocked = execute(
            &mut session,
            json!({"action":"conversation.room.summon","conversationId":id,"sandboxId":sid,"agentId":"codex","prompt":"Check scope","dryRun":true}),
        );
        assert_eq!(blocked["ok"], false);
        assert_eq!(blocked["escalation"]["kind"], "scope");
        assert_eq!(blocked["escalation"]["specialist"], "codex");
        assert_eq!(blocked["escalation"]["requestedScope"], json!(["outside"]));
        let page = execute(
            &mut session,
            json!({"action":"conversation.events.page","conversationId":id,"latest":true}),
        );
        assert_eq!(
            metadata(page["events"].as_array().unwrap().last().unwrap())["escalation"],
            blocked["escalation"]
        );
        assert_eq!(
            rpc(&mut session, promote.clone())["error"]["code"],
            "sandbox_scope_violation"
        );
        fs::remove_file(tree.join("outside")).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&repo, tree.join("src/link")).unwrap();
            assert_eq!(
                rpc(&mut session, promote.clone())["error"]["code"],
                "sandbox_scope_violation"
            );
            fs::remove_file(tree.join("src/link")).unwrap();
        }
        private_write(tree.join("src/file"), "updated\n").unwrap();
        private_write(tree.join("src/new"), [0, 255, 1, 99]).unwrap();
        let mut verify = inspect.clone();
        verify["verifyArgs"] = json!(["git", "rev-parse", "--verify", "refs/heads/missing"]);
        assert_eq!(
            execute(&mut session, verify.clone())["verification"]["ok"],
            false
        );
        assert_eq!(
            rpc(&mut session, promote.clone())["error"]["code"],
            "sandbox_verification_failed"
        );
        verify["verifyCommand"] = json!("git");
        verify["verifyArgs"] = json!(["rev-parse", "HEAD"]);
        let legacy = cli(&home, &verify);
        assert_eq!(legacy["verification"]["ok"], true);
        verify["action"] = json!("conversation.room.sandbox.verify");
        let good = execute(&mut session, verify);
        assert_eq!(good["verification"]["exitCode"], 0);
        assert_eq!(
            good["verification"]["output"].as_str().unwrap().trim(),
            prepared["baselineCommit"]
        );
        assert_eq!(good["promotable"], true);
        assert_eq!(good["changedFiles"], json!(["src/file", "src/new"]));
        private_write(tree.join("src/new"), [0, 255, 1, 100]).unwrap();
        assert_eq!(
            rpc(&mut session, promote.clone())["error"]["code"],
            "sandbox_verification_failed"
        );
        private_write(tree.join("src/new"), [0, 255, 1, 99]).unwrap();
        let turn = execute(
            &mut session,
            json!({"action":"conversation.room.summon","conversationId":id,"agentId":"codex","model":"astra","posture":"workcard","prompt":"Verify","dryRun":true,"sandboxId":sid}),
        );
        let page = execute(
            &mut session,
            json!({"action":"conversation.events.page","conversationId":id,"latest":true}),
        );
        let last = metadata(page["events"].as_array().unwrap().last().unwrap());
        assert_eq!(last["summonId"], turn["summonId"]);
        assert_eq!(last["changedFiles"], good["changedFiles"]);
        assert_eq!(last["diffStat"], good["diffStat"]);
        assert_eq!(fs::read(repo.join("src/file")).unwrap(), b"dirty\n");
        private_write(repo.join("src/file"), "conflict\n").unwrap();
        assert_eq!(
            rpc(&mut session, promote.clone())["error"]["code"],
            "sandbox_git_failed"
        );
        assert!(!repo.join("src/new").exists());
        private_write(repo.join("src/file"), "dirty\n").unwrap();
        assert_eq!(
            execute(&mut session, promote.clone())["promotedFiles"],
            good["changedFiles"]
        );
        assert_eq!(
            rpc(&mut session, promote)["error"]["code"],
            "sandbox_already_promoted"
        );
        assert_eq!(fs::read(repo.join("src/new")).unwrap(), [0, 255, 1, 99]);
        assert_eq!(fs::read(repo.join("src/file")).unwrap(), b"updated\n");
        assert_eq!(git(&repo, &["diff", "--cached"]), index);
        let page = execute(
            &mut session,
            json!({"action":"conversation.events.page","conversationId":id,"latest":true}),
        );
        let last = page["events"].as_array().unwrap().last().unwrap();
        assert_eq!(last["kind"], "availability");
        assert_eq!(
            metadata(last),
            json!({"kind":"dynamic-room.sandbox.promoted","sandboxId":sid,"specialist":"codex","promotedFiles":good["changedFiles"]})
        );
        assert!(last["parts"][1]["content"].as_str().unwrap().is_ascii());
        execute(
            &mut session,
            json!({"action":"conversation.room.sandbox.discard","sandboxId":sid}),
        );
        assert!(!tree.exists());
    }
}

#[test]
fn cold_boot_and_future_state_round_trip_on_both_interfaces() {
    let home = Home::uninitialized();
    let root = home.0.join("selected");
    let first = home.cli(
        &["state", "get", "--collection", "settings", "--json"],
        None,
    );
    assert_eq!(first["document"]["items"], json!([]));
    #[cfg(unix)]
    {
        assert_eq!(
            fs::metadata(&root).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
    let document = json!({"schemaVersion":"99.99.99","collection":"settings","extra":{"nested":true},"items":[]});
    let saved = home.cli(
        &[
            "state",
            "set",
            "--collection",
            "settings",
            "--stdin",
            "--json",
        ],
        Some(&document),
    );
    assert_eq!(saved["document"], document);
    let state = root.join("client-state");
    private_write(state.join("pins.json"), "{broken").unwrap();
    let db = state.join("conversations/conversations.sqlite3");
    private_dir(db.parent().unwrap()).unwrap();
    private_write(&db, []).unwrap();
    Connection::open(&db)
        .unwrap()
        .execute_batch(
            "CREATE TABLE schema_meta(key TEXT PRIMARY KEY,value TEXT NOT NULL);
         INSERT INTO schema_meta VALUES ('version','99.99.99');
         CREATE TABLE retained(value TEXT); INSERT INTO retained VALUES('keep');",
        )
        .unwrap();
    let mut rpc = Session::new(&home);
    rpc.call(json!(12), "state.get", json!({"collection":"settings"}));
    assert_eq!(
        rpc.next(),
        json!({"jsonrpc":"2.0","id":12,"result":{"ok":true,"collection":"settings","document":document}})
    );
    rpc.call(
        json!("set"),
        "state.set",
        json!({"collection":"settings","document":{"extension":[7]}}),
    );
    assert_eq!(rpc.next()["result"]["document"]["extension"], json!([7]));
    assert_eq!(
        home.cli(&["state", "get", "settings", "--json"], None)["document"]["extension"],
        json!([7])
    );
    rpc.call(
        json!("command"),
        "cli.execute",
        json!({"args":["state","get","--collection","settings","--json"]}),
    );
    let response = rpc.next();
    assert_eq!(response["result"]["exitCode"], 0);
    assert_eq!(
        response["result"]["json"]["document"]["extension"],
        json!([7])
    );
    let connection = Connection::open(db).unwrap();
    for (sql, expected) in [
        (
            "SELECT value FROM schema_meta WHERE key='version'",
            "99.99.99",
        ),
        ("SELECT value FROM retained", "keep"),
    ] {
        assert_eq!(
            connection
                .query_row(sql, [], |r| r.get::<_, String>(0))
                .unwrap(),
            expected
        );
    }
    let active_db = root.join("stores/conversation/current/conversations.sqlite3");
    let active_conn = Connection::open(active_db).unwrap();
    assert_eq!(
        active_conn
            .query_row(
                "SELECT name FROM sqlite_schema WHERE type='table' AND name='events'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
        "events"
    );
    assert!(!home.0.join("unused").exists());
    assert!(!home.0.join(".lico-up").exists());
    assert_eq!(
        fs::read_to_string(state.join("pins.json")).unwrap(),
        "{broken"
    );
}

#[test]
fn malformed_frames_notifications_and_live_subscription_control() {
    let home = Home::new();
    let mut rpc = Session::new(&home);
    for (line, id, code) in [
        ("{", Value::Null, -32700),
        (r#"{"method":"rpc.ping"}"#, Value::Null, -32600),
        (
            r#"{"jsonrpc":"2.0","method":"not.known","id":2}"#,
            json!(2),
            -32601,
        ),
        (
            r#"{"jsonrpc":"2.0","method":"state.get","params":false,"id":"bad"}"#,
            json!("bad"),
            -32602,
        ),
    ] {
        writeln!(rpc.input.as_mut().unwrap(), "{line}").unwrap();
        let frame = rpc.next();
        assert_eq!(frame["id"], id);
        assert_eq!(frame["error"]["code"], code);
    }
    writeln!(
        rpc.input.as_mut().unwrap(),
        r#"{{"jsonrpc":"2.0","method":"rpc.ping"}}"#
    )
    .unwrap();
    rpc.call(
        json!("obs"),
        "catalog.observe",
        json!({"partitionKey":"fixture","subscribe":true}),
    );
    assert_eq!(
        rpc.next(),
        json!({"jsonrpc":"2.0","method":"licoup.stream.event","params":{"requestId":"obs","sequence":1,"topic":"catalog","event":{"observed":false,"uiObservedRevision":-1}}})
    );
    rpc.call(json!(3), "rpc.ping", json!({}));
    assert_eq!(
        rpc.next(),
        json!({"jsonrpc":"2.0","id":3,"result":{"ok":true,"protocol":"jsonrpc-2.0"}})
    );
    let refreshed = home.cli(&["catalog","refresh","--params",r#"{"partitionKey":"fixture","sourceRevision":1,"catalogRevision":"rev","audienceRevision":1,"tools":[{"name":"sample"}]}"#,"--json"],None);
    assert_eq!(refreshed["outcome"], "replaced");
    let change = rpc.next();
    assert_eq!(change["params"]["requestId"], "obs");
    assert_eq!(change["params"]["sequence"], 2);
    assert_eq!(change["params"]["event"]["changed"], true);
    let list = home.cli(
        &[
            "catalog",
            "list",
            "--params",
            r#"{"partitionKey":"fixture"}"#,
            "--json",
        ],
        None,
    );
    assert!(list.to_string().contains("sample"), "{list}");
    rpc.call(json!(5), "rpc.cancel", json!({"id":"obs"}));
    let done = [rpc.next(), rpc.next()];
    for id in [json!(5), json!("obs")] {
        assert!(
            done.iter()
                .any(|f| f["id"] == id && f["result"]["cancelled"] == true)
        );
    }
}

#[test]
fn unreadable_conversation_data_does_not_gate_independent_rpc() {
    let home = Home::new();
    let root = home.0.join("selected");
    let db = root.join("stores/conversation/current/conversations.sqlite3");
    private_dir(db.parent().unwrap()).unwrap();
    private_write(&db, b"invalid SQLite fixture").unwrap();
    let mut rpc = Session::new(&home);
    rpc.call(json!(1), "state.get", json!({"collection":"settings"}));
    assert_eq!(rpc.next()["result"]["document"]["items"], json!([]));
    rpc.call(
        json!(2),
        "state.get",
        json!({"collection":"settings","portableDataDir":home.0.join("foreign")}),
    );
    assert_eq!(rpc.next()["error"]["code"], -32602);
    // Zero-brick quarantine: unreadable current store is quarantined byte-for-byte
    // and a clean current store is initialized immediately.
    rpc.call(
        json!(3),
        "client.conversation.execute",
        json!({"action":"conversation.list"}),
    );
    assert_eq!(rpc.next()["result"]["ok"], true);
    rpc.call(json!(4), "rpc.ping", json!({}));
    assert_eq!(rpc.next()["result"]["ok"], true);
    assert!(!home.0.join("foreign").exists());
    let quarantined_root = root.join("stores/conversation/quarantined");
    let quarantined_entry = fs::read_dir(&quarantined_root)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert_eq!(
        fs::read(quarantined_entry.join("conversations.sqlite3")).unwrap(),
        b"invalid SQLite fixture"
    );
}

#[test]
fn recovered_store_dispatches_on_existing_sessions_and_preserves_one_message() {
    let home = Home::new();
    let db = home
        .0
        .join("selected/stores/conversation/current/conversations.sqlite3");
    private_dir(&db).unwrap();
    let mut rpc = Session::new(&home);
    let mut peer = Session::new(&home);
    let method = "client.conversation.execute";
    for session in [&mut rpc, &mut peer] {
        session.call(json!(1), method, json!({"action":"conversation.list"}));
        assert!(session.next().get("error").is_some());
        session.call(json!(2), "rpc.ping", json!({}));
        assert_eq!(session.next()["result"]["ok"], true);
    }
    fs::remove_dir(&db).unwrap();
    for session in [&mut rpc, &mut peer] {
        session.call(json!(3), method, json!({"action":"conversation.list"}));
    }
    let groups = rpc.next()["result"]["result"].clone();
    assert_eq!(peer.next()["result"]["result"], groups);
    assert_eq!(groups[0]["membershipCount"], 1);
    let id = &groups[0]["id"];
    rpc.call(
        json!(4),
        method,
        json!({"action":"conversation.get","conversationId":id}),
    );
    let owner = &rpc.next()["result"]["result"]["memberships"][0];
    assert_eq!(owner["principal"]["kind"], "human");
    rpc.call(
        json!(5),
        method,
        json!({
            "action":"conversation.message.post","conversationId":id,
            "authorMembershipId":owner["id"],"content":"local only"
        }),
    );
    let event = &rpc.next()["result"]["result"]["event"];
    assert_eq!(event["state"], "finalized");
    rpc.call(
        json!(6),
        method,
        json!({
            "action":"conversation.dispatch.after-post","conversationId":id,
            "eventId":event["id"],"suppressAssistant":true
        }),
    );
    let response = rpc.next();
    assert_eq!(response["result"]["ok"], true, "{response}");
    drop(peer);
    drop(rpc);
    assert!(
        home.command()
            .args(["rpc", "conversation-host", "--stop"])
            .status()
            .unwrap()
            .success()
    );
    let mut reopened = Session::new(&home);
    reopened.call(
        json!(7),
        method,
        json!({"action":"conversation.events.page","conversationId":id,"latest":true}),
    );
    let page = &reopened.next()["result"]["result"];
    assert_eq!(page["totalCount"], 1);
    assert_eq!(page["events"][0]["id"], event["id"]);
    assert_eq!(page["events"][0]["parts"][0]["content"], "local only");
}

#[test]
fn builtin_agent_send_reaches_the_bundled_child_without_an_installed_profile() {
    let home = Home::new();
    let project = home.0.join("project");
    private_dir(&project).unwrap();
    let mut rpc = Session::new(&home);
    // No server can listen on destination port zero. A protocol error from
    // the child proves the real launch, handshake and prompt all succeeded.
    rpc.call(
        json!(1),
        "agent.conversation.send",
        json!({"agent":"lico-agent","text":"hello","model":"offline-model","cwd":project,"gatewayPort":0}),
    );
    let mut events = Vec::new();
    let reply = loop {
        let frame = rpc.next();
        if frame["id"] == 1 {
            break frame;
        }
        if frame["method"] == "licoup.stream.event" {
            events.push(frame["params"].clone());
        }
    };
    assert!(
        events.len() >= 2,
        "expected user message + accepted events, got {events:?}"
    );
    assert_eq!(events[0]["sequence"], 1);
    assert_eq!(events[0]["event"]["event"], "conversation.user.message");
    assert_eq!(events[0]["event"]["payload"]["text"], "hello");
    let turn_handle = events[0]["event"]["turnHandle"]
        .as_str()
        .expect("turnHandle on user message");
    assert!(!turn_handle.is_empty());
    assert_eq!(events[1]["sequence"], 2);
    assert_eq!(events[1]["event"]["event"], "agent.turn.accepted");
    assert_eq!(events[1]["event"]["turnHandle"], turn_handle);
    let result = &reply["result"];
    assert_eq!(result["driverId"], "lico-agent-rpc", "{reply}");
    assert_eq!(result["ok"], false);
    assert_eq!(result["error"]["stage"], "protocol/error");
    assert_eq!(result["error"]["code"], "lico_agent_turn_failed");
}

#[test]
fn execution_replays_a_stored_turn_and_detach_cannot_cancel_it() {
    use lico::domain::client_conversation::{ConversationStore, DispatchState};

    let home = Home::new();
    let root = home.0.join("selected");
    lico_foundation::platform::file_security::ensure_private_dir(&root).unwrap();
    let store = ConversationStore::open(&root).unwrap();
    let scope = store
        .prepare_runtime_dispatch("synthetic", "", "stored request", None, None, None, None)
        .unwrap();
    store
        .record_runtime_request(
            &scope,
            &json!({"agent":"synthetic","text":"stored request"}),
        )
        .unwrap();
    store
        .append_runtime_frame(
            &scope,
            1,
            &json!({"event":"agent.turn.accepted","cursor":1}),
        )
        .unwrap();
    store
        .finish_runtime_dispatch(
            &scope,
            &json!({"ok":true,"output":"stored reply"}),
            DispatchState::Completed,
            None,
        )
        .unwrap();
    let mut rpc = Session::new(&home);
    let observer = r#"watch."exec""#;
    let mut params = json!({
        "turnHandle":scope.dispatch_id,
        "membershipId":scope.membership_id,
        "conversationId":scope.conversation_id,
    });
    rpc.call(
        json!(observer),
        "agent.conversation.execution",
        params.clone(),
    );
    let mut kinds = Vec::new();
    loop {
        let frame = rpc.next();
        if frame["id"] == observer {
            assert_eq!(frame["result"]["status"], "completed", "{frame}");
            assert_eq!(frame["result"]["observationAvailable"], false);
            assert_eq!(frame["result"]["terminalPayloadAvailable"], true);
            break;
        }
        assert_eq!(frame["params"]["requestId"], observer);
        if let Some(kind) = frame
            .pointer("/params/event/record/kind")
            .and_then(Value::as_str)
        {
            kinds.push(kind.to_owned());
        }
    }
    assert_eq!(kinds, ["request", "runtime", "terminal"]);
    rpc.call(json!(22), "rpc.ping", json!({}));
    assert_eq!(rpc.next()["result"]["ok"], true);
    params["requestId"] = json!("unknown-observer");
    rpc.call(json!(23), "agent.conversation.execution.detach", params);
    assert_eq!(rpc.next()["result"]["detached"], false);
    assert_eq!(
        store
            .dispatch_record(&scope.dispatch_id)
            .unwrap()
            .unwrap()
            .state,
        DispatchState::Completed
    );
}
