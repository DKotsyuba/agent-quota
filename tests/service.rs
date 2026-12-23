//! End-to-end service checks with isolated local state and synthetic collectors.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "Explicit fixture assertions"
)]

use rmcp::{ServiceExt, model::CallToolRequestParams, transport::TokioChildProcess};
use serde_json::{Value, json};
use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, Command},
};

/// Resolves an explicitly supplied shipped binary or the Cargo-built product.
fn binary() -> PathBuf {
    std::env::var_os("MCP_TEST_BINARY")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_agent-quota")))
}

/// Reads one versioned API response from the test-owned socket.
async fn request(socket: &Path, method: &str) -> Value {
    let mut stream = tokio::net::UnixStream::connect(socket).await.unwrap();
    stream
        .write_all(format!("{}\n", json!({"version":1,"method":method,"accounts":[]})).as_bytes())
        .await
        .unwrap();
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).await.unwrap();
    serde_json::from_str(&line).unwrap()
}

/// Waits for a successful service response matching the supplied observation.
async fn wait_for(socket: &Path, method: &str, predicate: impl Fn(&Value) -> bool) -> Value {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if socket.exists()
                && let Ok(Ok(value)) = tokio::time::timeout(Duration::from_millis(300), async {
                    let mut stream = tokio::net::UnixStream::connect(socket).await?;
                    stream
                        .write_all(
                            format!("{}\n", json!({"version":1,"method":method,"accounts":[]}))
                                .as_bytes(),
                        )
                        .await?;
                    let mut line = String::new();
                    BufReader::new(stream).read_line(&mut line).await?;
                    serde_json::from_str(&line).map_err(std::io::Error::other)
                })
                .await
                && predicate(&value)
            {
                return value;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("service observation deadline")
}

/// Starts one uninstalled service with a private synthetic home and config.
fn start(home: &Path, config: &Path, socket: &Path) -> Child {
    Command::new(binary())
        .arg("serve")
        .arg("--home")
        .arg(home)
        .arg("--config")
        .arg(config)
        .arg("--socket")
        .arg(socket)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

/// Requests graceful shutdown of this owned child and waits for its completion.
async fn stop(child: &mut Child) {
    let pid = i32::try_from(child.id().expect("live test child")).unwrap();
    // SAFETY: pid is the still-owned, unreaped child created by this test.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    assert!(
        tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

/// Creates an executable synthetic collector; no provider or real login is touched.
fn write_script(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

/// Two observations produce a persisted forecast; a failed next round keeps it.
#[tokio::test]
async fn service_collects_forecasts_and_retains_last_good_data() {
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let home = root.path().join("home");
    let config = root.path().join("config.toml");
    let socket = root.path().join("quota.sock");
    let script = root.path().join("collector.sh");
    let counter = root.path().join("counter");
    write_script(
        &script,
        r#"#!/bin/sh
set -eu
n=0
if [ -f "$1" ]; then n=$(cat "$1"); fi
n=$((n + 1))
printf '%s' "$n" > "$1"
cat >/dev/null
remaining=$((100 - n * 10))
if [ "$remaining" -lt 0 ]; then remaining=0; fi
observed=$(date +%s)
printf '{"version":1,"windows":[{"pool":"primary","window":"five_hour","models":["model-a"],"remaining_percent":%s,"observed_at":%s,"valid_until":4000000000,"reset_at":4000000000}],"credit_balance":{"has_credits":true,"unlimited":false,"balance":"123.4500"},"reset_credits":{"known":true,"available_count":2,"credits":[{"id":"fixture-credit","provider_kind":"FIVE_HOUR","label":"Fixture credit","scope":"five_hour","resets_left":null,"usable_now":true,"granted_at":null,"expires_at":4000000000}]}}' "$remaining" "$observed"
"#,
    );
    std::fs::write(
        &config,
        format!(
            r#"
interval_seconds = 1
[[sources]]
account = "fixture"
provider = "codex"
auth_family = "openai"
credential = "native:codex"
native_directory = "/synthetic/login"
models = [{{ id = "model-a" }}]
[sources.harness]
id = "codex"
binary = "/bin/true"
[sources.collector]
command = "/bin/sh"
args = ["{}", "{}"]
source = "fixture-source"
"#,
            script.display(),
            counter.display()
        ),
    )
    .unwrap();
    let before_start = Command::new(binary())
        .arg("doctor")
        .arg("--json")
        .arg("--socket")
        .arg(&socket)
        .output()
        .await
        .unwrap();
    assert!(!before_start.status.success());
    let doctor: Value = serde_json::from_slice(&before_start.stdout).unwrap();
    assert_eq!(doctor["local_ready"], false);
    assert_eq!(doctor["service"], "unavailable");
    let mut child = start(&home, &config, &socket);
    let first = wait_for(&socket, "snapshot", |value| {
        value["result"]["accounts"][0]["models"][0]["state"] == "known"
    })
    .await;
    let ready = Command::new(binary())
        .arg("doctor")
        .arg("--json")
        .arg("--socket")
        .arg(&socket)
        .output()
        .await
        .unwrap();
    assert!(ready.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&ready.stdout).unwrap()["service"],
        "running"
    );
    let scope = request(&socket, "scope_options").await;
    assert_eq!(scope["result"]["accounts"], json!(["fixture"]));
    assert_eq!(scope["result"]["models"], json!(["model-a"]));
    let epoch = first["result"]["source_epoch"].as_str().unwrap().to_owned();
    let second = wait_for(&socket, "snapshot", |value| {
        value["result"]["accounts"][0]["windows"][0]["forecast"]["burn_percent_per_hour"]
            .as_f64()
            .is_some_and(|rate| rate > 0.0)
    })
    .await;
    assert_eq!(
        second["result"]["accounts"][0]["models"][0]["model"],
        "model-a"
    );
    assert_eq!(second["result"]["coverage"]["state"], "complete");
    let balance = serde_json::json!({"has_credits":true,"unlimited":false,"balance":"123.4500"});
    assert_eq!(second["result"]["accounts"][0]["credit_balance"], balance);
    assert_eq!(
        second["result"]["accounts"][0]["reset_credits"]["available_count"],
        2
    );
    let output = Command::new(binary())
        .arg("limits")
        .arg("--socket")
        .arg(&socket)
        .arg("--account")
        .arg("fixture")
        .arg("--model")
        .arg("model-a")
        .output()
        .await
        .unwrap();
    assert!(output.status.success());
    let cli: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(cli["accounts"][0]["models"][0]["state"], "known");
    assert_eq!(cli["accounts"][0]["credit_balance"], balance);
    let credits = &cli["accounts"][0]["reset_credits"];
    assert_eq!(credits["known"], true);
    assert_eq!(credits["available_count"], 2);
    assert_eq!(credits["credits"][0]["id"], "fixture-credit");
    assert!(credits["observed_at"].is_number());
    let invalid = Command::new(binary())
        .arg("limits")
        .arg("--socket")
        .arg(&socket)
        .arg("--account")
        .arg("fixture")
        .arg("--model")
        .arg("absent-model")
        .output()
        .await
        .unwrap();
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("unknown_model"));

    let mut mcp = Command::new(binary());
    mcp.arg("mcp")
        .arg("--socket")
        .arg(&socket)
        .env_clear()
        .env("HOME", root.path())
        .kill_on_drop(true)
        .stderr(Stdio::null());
    let client = ().serve(TokioChildProcess::new(mcp).unwrap()).await.unwrap();
    let reply = client
        .call_tool(CallToolRequestParams::new("get_quota"))
        .await
        .unwrap();
    let wire = serde_json::to_value(reply).unwrap();
    assert_eq!(wire["isError"], false, "{wire}");
    let text = wire["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("model-a"));
    assert!(text.contains("reset credits: known | available count: 2"));
    assert!(text.contains("paid credits: 123.45"));
    assert!(text.contains("\"fixture-credit\""));
    let capacity = client
        .call_tool(CallToolRequestParams::new("get_capacity"))
        .await
        .unwrap();
    let wire = serde_json::to_value(capacity).unwrap();
    assert_eq!(wire["isError"], false, "{wire}");
    let text = wire["content"][0]["text"].as_str().unwrap();
    assert!(text.starts_with("Capacity order at "), "{text}");
    assert!(text.contains("1. \"codex\" | status: available"), "{text}");
    assert!(!text.contains("fixture\""), "{text}");
    client.cancel().await.unwrap();
    let output = Command::new(binary())
        .arg("capacity")
        .arg("--socket")
        .arg(&socket)
        .output()
        .await
        .unwrap();
    assert!(output.status.success());
    let cli: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(cli["providers"][0]["provider"], "codex");
    assert_eq!(cli["providers"][0]["models"][0]["status"], "available");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("\"fixture\""));
    let hook = Command::new(binary())
        .args(["hook", "context", "--host", "codex", "--socket"])
        .arg(&socket)
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    assert!(hook.status.success());
    let envelope: Value = serde_json::from_slice(&hook.stdout).unwrap();
    assert_eq!(
        envelope["hookSpecificOutput"]["hookEventName"],
        "UserPromptSubmit"
    );
    let context = envelope["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    // The fixture's reset lies far beyond a 5h period, so pace is unknown, not inferred.
    assert!(
        context.starts_with("Quota update · provider capacity order by pace"),
        "{context}"
    );
    assert!(
        context.contains("\ncodex · unknown 5h (reset_outside_period)"),
        "{context}"
    );
    for (command, method_key) in [("capacity", "providers"), ("limits", "accounts")] {
        let output = Command::new(binary())
            .args([command, "--pace", "--socket"])
            .arg(&socket)
            .output()
            .await
            .unwrap();
        assert!(output.status.success());
        let pace: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(pace["schema_version"], 1);
        assert_eq!(pace["pace_policy_version"], 1);
        assert_eq!(pace["priority_revision"], 0);
        assert!(pace[method_key].is_array(), "{pace}");
    }
    let pace = request(&socket, "pace_snapshot").await;
    let binding = &pace["result"]["accounts"][0]["bindings"][0];
    assert_eq!(binding["pace_state"], "unknown");
    assert_eq!(binding["eligibility"], "unverified");
    assert_eq!(binding["reason_code"], "reset_outside_period");
    assert_eq!(
        pace["result"]["capacity"]["providers"][0]["models"][0]["reason_code"],
        "reset_outside_period"
    );
    write_script(&script, "#!/bin/sh\ncat >/dev/null\nexit 7\n");
    let failed = wait_for(&socket, "status", |value| {
        value["result"]["last_collection"]["sources"][0]["status"] == "failed"
    })
    .await;
    assert_eq!(
        failed["result"]["last_collection"]["sources"][0]["issues"][0],
        "collector_exit_status:7"
    );
    let retained = request(&socket, "snapshot").await;
    assert_eq!(
        retained["result"]["accounts"][0]["models"][0]["state"],
        "known"
    );
    assert_eq!(retained["result"]["coverage"]["state"], "partial");
    stop(&mut child).await;
    assert!(!socket.exists());
    let mut restarted = start(&home, &config, &socket);
    let after = wait_for(&socket, "snapshot", |value| {
        value["result"]["source_epoch"].is_string()
    })
    .await;
    assert_eq!(after["result"]["source_epoch"], epoch);
    assert_eq!(after["result"]["accounts"][0]["credit_balance"], balance);
    assert_eq!(
        after["result"]["accounts"][0]["models"][0]["state"],
        "known"
    );
    stop(&mut restarted).await;
}

/// A collector that echoes private stdin is rejected without exposing the token.
#[tokio::test]
async fn echoed_credential_never_reaches_status_or_snapshot() {
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let home = root.path().join("home");
    let config = root.path().join("config.toml");
    let socket = root.path().join("quota.sock");
    let token = root.path().join("credential");
    std::fs::write(&token, "synthetic-token-canary").unwrap();
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(
        &config,
        format!(
            r#"
interval_seconds = 1
[[sources]]
account = "fixture"
provider = "codex"
auth_family = "openai"
credential = "file:{}"
models = [{{ id = "model-a" }}]
[sources.harness]
id = "codex"
binary = "/bin/true"
[sources.collector]
command = "/bin/cat"
source = "fixture-source"
"#,
            token.display()
        ),
    )
    .unwrap();
    let mut child = start(&home, &config, &socket);
    let status = wait_for(&socket, "status", |value| {
        value["result"]["last_collection"]["sources"][0]["status"] == "failed"
    })
    .await;
    assert_eq!(
        status["result"]["last_collection"]["sources"][0]["issues"][0],
        "collector_output_contains_credential"
    );
    assert!(!status.to_string().contains("synthetic-token-canary"));
    let snapshot = request(&socket, "snapshot").await;
    assert!(!snapshot.to_string().contains("synthetic-token-canary"));
    assert_eq!(
        snapshot["result"]["accounts"][0]["models"][0]["state"],
        "unknown"
    );
    stop(&mut child).await;
}

/// A disabled collector keeps its model visible as unknown and never reads its credential.
#[tokio::test]
async fn disabled_collection_keeps_unknown_scope() {
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let home = root.path().join("home");
    let config = root.path().join("config.toml");
    let socket = root.path().join("quota.sock");
    std::fs::write(
        &config,
        r#"
interval_seconds = 1
[[sources]]
account = "fixture"
provider = "codex"
auth_family = "openai"
credential = "file:/synthetic/must-not-be-read"
limits_source = "none"
models = [{ id = "model-a" }]
[sources.harness]
id = "codex"
binary = "/bin/true"
"#,
    )
    .unwrap();
    let mut child = start(&home, &config, &socket);
    let response = wait_for(&socket, "snapshot", |value| {
        value["result"]["coverage"]["state"] == "partial"
    })
    .await;
    assert_eq!(
        response["result"]["accounts"][0]["models"][0]["state"],
        "unknown"
    );
    assert_eq!(
        response["result"]["coverage"]["unobserved"][0]["reason"],
        "limits_source_none"
    );
    stop(&mut child).await;
}

/// Tests external ingestion and fencing, including the same-UID shell handoff.
/// This does not qualify systemd, deployment checks, or switching between UIDs.
#[tokio::test]
async fn external_probe_and_owner_ingest_preserve_scope() {
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let home = root.path().join("home");
    let worker_home = root.path().join("worker-home");
    let config = root.path().join("config.toml");
    let socket = root.path().join("quota.sock");
    let script = root.path().join("probe.sh");
    let token = root.path().join("credential");
    write_script(
        &script,
        r#"#!/bin/sh
cat >/dev/null
observed=$(date +%s)
printf '{"version":1,"windows":[{"pool":"primary","window":"hour","models":["model-a"],"remaining_percent":73,"observed_at":%s,"valid_until":4000000000,"reset_at":4000000000}]}' "$observed"
"#,
    );
    let config_text = format!(
        r#"
interval_seconds = 300
[[sources]]
account = "fixture"
provider = "codex"
auth_family = "openai"
credential = "file:{}"
execution = "external"
models = [{{ id = "model-a" }}]
[sources.harness]
id = "codex"
binary = "/bin/true"
[sources.collector]
command = "/bin/sh"
args = ["{}"]
source = "fixture-source"
"#,
        token.display(),
        script.display()
    );
    std::fs::write(&config, &config_text).unwrap();
    let mut child = start(&home, &config, &socket);
    let status = wait_for(&socket, "status", |value| {
        value["result"]["last_collection"]["sources"][0]["status"] == "external"
    })
    .await;
    assert!(
        status["result"]["last_collection"]["sources"][0]["issues"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let before = request(&socket, "snapshot").await;
    assert_eq!(
        before["result"]["accounts"][0]["models"][0]["state"],
        "unknown"
    );
    assert_eq!(before["result"]["coverage"]["state"], "partial");
    std::fs::write(&token, "synthetic-worker-secret").unwrap();
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    let wrapper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/systemd/agent-quota-owner-collect.sh");
    let mut wrapper_command = Command::new("/bin/bash");
    wrapper_command
        .arg("-c")
        .arg(
            r#"source "$1"; lock_directory="$2"; run_as() { shift; /usr/bin/env -i "$@"; }; collect"#,
        )
        .arg("fixture")
        .arg(wrapper)
        .arg(root.path())
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", root.path())
        .env("TMPDIR", root.path())
        .env("TMP", root.path())
        .env("TEMP", root.path())
        .env("AQ_BINARY", binary())
        .env("AQ_CONFIG", &config)
        .env("AQ_SOCKET", &socket)
        .env("AQ_SERVICE_USER", "fixture")
        .env("AQ_SERVICE_TMP", root.path())
        .env("AQ_PROBE_USER", "fixture")
        .env("AQ_PROBE_OS_HOME", root.path())
        .env("AQ_PROBE_PRIVATE_HOME", &worker_home)
        .env("AQ_PROBE_TMP", root.path())
        .env("AQ_PROBE_PATH", "/usr/bin:/bin")
        .env("AQ_ACCOUNT", "fixture")
        .env("AQ_PROVIDER", "codex")
        .env("AQ_SOURCE", "fixture-source")
        .kill_on_drop(true);
    let wrapper_output = tokio::time::timeout(Duration::from_secs(15), wrapper_command.output())
        .await
        .expect("wrapper deadline")
        .unwrap();
    assert!(wrapper_output.status.success(), "wrapper collection failed");
    assert!(!String::from_utf8_lossy(&wrapper_output.stdout).contains("synthetic-worker-secret"));
    assert!(!String::from_utf8_lossy(&wrapper_output.stderr).contains("synthetic-worker-secret"));
    let wrapped = request(&socket, "snapshot").await;
    assert_eq!(
        wrapped["result"]["accounts"][0]["models"][0]["state"],
        "known"
    );
    assert_eq!(
        wrapped["result"]["accounts"][0]["models"][0]["remaining_percent"],
        73.0
    );
    assert_eq!(wrapped["result"]["coverage"]["state"], "complete");

    let probe = Command::new(binary())
        .arg("probe")
        .arg("--home")
        .arg(&worker_home)
        .arg("--config")
        .arg(&config)
        .arg("--account")
        .arg("fixture")
        .arg("--provider")
        .arg("codex")
        .arg("--source")
        .arg("fixture-source")
        .output()
        .await
        .unwrap();
    assert!(
        probe.status.success(),
        "{}",
        String::from_utf8_lossy(&probe.stderr)
    );
    assert!(!String::from_utf8_lossy(&probe.stdout).contains("synthetic-worker-secret"));
    let mut ingest = Command::new(binary())
        .arg("ingest")
        .arg("--socket")
        .arg(&socket)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    ingest
        .stdin
        .take()
        .unwrap()
        .write_all(&probe.stdout)
        .await
        .unwrap();
    let accepted = ingest.wait_with_output().await.unwrap();
    assert!(
        accepted.status.success(),
        "{}",
        String::from_utf8_lossy(&accepted.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&accepted.stdout).unwrap()["stored"],
        true
    );
    let after = request(&socket, "snapshot").await;
    assert_eq!(
        after["result"]["accounts"][0]["models"][0]["state"],
        "known"
    );
    assert_eq!(after["result"]["coverage"]["state"], "complete");

    std::fs::write(
        &config,
        format!("{config_text}\n# changed after the probe\n"),
    )
    .unwrap();
    let mut stale = Command::new(binary())
        .arg("ingest")
        .arg("--socket")
        .arg(&socket)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    stale
        .stdin
        .take()
        .unwrap()
        .write_all(&probe.stdout)
        .await
        .unwrap();
    let stale = stale.wait_with_output().await.unwrap();
    assert!(!stale.status.success());
    assert!(String::from_utf8_lossy(&stale.stderr).contains("config_changed"));
    let retained = request(&socket, "snapshot").await;
    assert_eq!(retained["result"]["revision"], after["result"]["revision"]);
    stop(&mut child).await;
}

/// An ended Claude login is found by the real probe, reported by the real launcher function
/// under a service-user handoff, and shown by status, snapshots and the hook; a restored login
/// clears it. Only fake credentials are used and none of them is ever printed.
#[tokio::test]
async fn logged_out_claude_login_is_reported_end_to_end() {
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let home = root.path().join("home");
    let worker_home = root.path().join("worker-home");
    let login = root.path().join("claude-config");
    std::fs::create_dir(&login).unwrap();
    let credentials = login.join(".credentials.json");
    let config = root.path().join("config.toml");
    let socket = root.path().join("quota.sock");
    let script = root.path().join("probe.sh");
    let write_login = |document: &str| {
        std::fs::write(&credentials, document).unwrap();
        std::fs::set_permissions(&credentials, std::fs::Permissions::from_mode(0o600)).unwrap();
    };
    // The incident's file: both tokens emptied, the login ended by time limit.
    write_login(
        r#"{"claudeAiOauth":{"accessToken":"","refreshToken":"","expiresAt":1000,"refreshTokenExpiresAt":2000,"loginEnded":"time_limit","subscriptionType":"max"}}"#,
    );
    write_script(
        &script,
        r#"#!/bin/sh
cat >/dev/null
observed=$(date +%s)
printf '{"version":1,"windows":[{"pool":"primary","window":"five_hour","models":["opus"],"remaining_percent":73,"observed_at":%s,"valid_until":4000000000,"reset_at":4000000000}]}' "$observed"
"#,
    );
    std::fs::write(
        &config,
        format!(
            r#"
interval_seconds = 300
[[sources]]
account = "claude-fixture"
provider = "claude"
auth_family = "anthropic"
credential = "native:claude-code"
native_directory = "{}"
execution = "external"
title = "Claude Max (fixture)"
login_hint = "run /login"
models = [{{ id = "opus" }}]
[sources.harness]
id = "claude-code"
binary = "/bin/true"
[sources.collector]
command = "/bin/sh"
args = ["{}"]
source = "claude-oauth-usage"
"#,
            login.display(),
            script.display()
        ),
    )
    .unwrap();
    let mut child = start(&home, &config, &socket);
    wait_for(&socket, "status", |value| {
        value["result"]["last_collection"]["sources"][0]["status"] == "external"
    })
    .await;
    let wrapper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/systemd/agent-quota-owner-collect.sh");
    let collect = || {
        let mut command = Command::new("/bin/bash");
        command
            .arg("-c")
            .arg(
                r#"source "$1"; lock_directory="$2"; run_as() { shift; /usr/bin/env -i "$@"; }; collect"#,
            )
            .arg("fixture")
            .arg(&wrapper)
            .arg(root.path())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", root.path())
            .env("TMPDIR", root.path())
            .env("TMP", root.path())
            .env("TEMP", root.path())
            .env("AQ_BINARY", binary())
            .env("AQ_CONFIG", &config)
            .env("AQ_SOCKET", &socket)
            .env("AQ_SERVICE_USER", "fixture")
            .env("AQ_SERVICE_TMP", root.path())
            .env("AQ_PROBE_USER", "fixture")
            .env("AQ_PROBE_OS_HOME", root.path())
            .env("AQ_PROBE_PRIVATE_HOME", &worker_home)
            .env("AQ_PROBE_TMP", root.path())
            .env("AQ_PROBE_PATH", "/usr/bin:/bin")
            .env("AQ_ACCOUNT", "claude-fixture")
            .env("AQ_PROVIDER", "claude")
            .env("AQ_SOURCE", "claude-oauth-usage")
            .kill_on_drop(true);
        async move {
            tokio::time::timeout(Duration::from_secs(15), command.output())
                .await
                .expect("wrapper deadline")
                .unwrap()
        }
    };
    let hook = |input: &'static [u8]| {
        let state = root.path().to_owned();
        let socket = socket.clone();
        async move {
            let mut child = Command::new(binary())
                .args(["hook", "context", "--host", "claude", "--socket"])
                .arg(socket)
                .env("XDG_STATE_HOME", state)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(input).await.unwrap();
            let output = child.wait_with_output().await.unwrap();
            assert!(output.status.success() && output.stderr.is_empty());
            String::from_utf8(output.stdout).unwrap()
        }
    };

    let failed = collect().await;
    assert!(!failed.status.success());
    assert_eq!(
        String::from_utf8_lossy(&failed.stderr).trim(),
        "quota owner collection: probe failed: credential_logged_out"
    );
    let status_cli = Command::new(binary())
        .arg("service-status")
        .arg("--socket")
        .arg(&socket)
        .output()
        .await
        .unwrap();
    assert!(status_cli.status.success());
    let status: Value = serde_json::from_slice(&status_cli.stdout).unwrap();
    let failures = status["probe_failures"].as_array().unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0]["account"], "claude-fixture");
    assert_eq!(failures[0]["provider"], "claude");
    assert_eq!(failures[0]["source"], "claude-oauth-usage");
    assert_eq!(failures[0]["code"], "credential_logged_out");
    assert_eq!(failures[0]["login_hint"], "run /login");
    assert!(failures[0]["since"].as_f64().unwrap() > 1_700_000_000.0);
    let since = failures[0]["since"].as_f64().unwrap();
    // A repeated failed run keeps the original start.
    assert!(!collect().await.status.success());
    let again = request(&socket, "status").await;
    assert_eq!(again["result"]["probe_failures"][0]["since"], since);

    for method in ["snapshot", "pace_snapshot"] {
        let read = request(&socket, method).await;
        let account = &read["result"]["accounts"][0];
        assert_eq!(
            account["probe_failures"][0]["code"], "credential_logged_out",
            "{method}"
        );
        assert_eq!(
            account["probe_failures"][0]["login_hint"], "run /login",
            "{method}"
        );
        assert_eq!(
            account["identity"]["title"], "Claude Max (fixture)",
            "{method}"
        );
    }
    let pace = request(&socket, "pace_capacity").await;
    assert_eq!(
        pace["result"]["providers"][0]["probe_failures"][0]["account_title"],
        "Claude Max (fixture)"
    );
    let line = hook(br#"{"session_id":"one","hook_event_name":"UserPromptSubmit"}"#).await;
    let envelope: Value = serde_json::from_str(&line).unwrap();
    let context = envelope["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    let claude = context
        .lines()
        .find(|line| line.starts_with("claude"))
        .unwrap();
    assert!(
        claude.starts_with("claude · LOGGED OUT since ")
            && claude.ends_with(" — run /login for account Claude Max (fixture)"),
        "{context}"
    );
    assert!(
        !claude.contains("unknown") && !claude.contains("stale"),
        "{context}"
    );

    // Restoring a valid-looking login lets the next probe collect and clears the failure.
    write_login(
        r#"{"claudeAiOauth":{"accessToken":"SYNTHETIC_ACCESS_SECRET","refreshToken":"SYNTHETIC_REFRESH_SECRET","expiresAt":4000000000000,"refreshTokenExpiresAt":4000000000000,"subscriptionType":"max"}}"#,
    );
    let recovered = collect().await;
    assert!(
        recovered.status.success(),
        "{}",
        String::from_utf8_lossy(&recovered.stderr)
    );
    for output in [
        &failed.stdout,
        &failed.stderr,
        &recovered.stdout,
        &recovered.stderr,
        &status_cli.stdout,
    ] {
        let text = String::from_utf8_lossy(output);
        assert!(
            !text.contains("SYNTHETIC_ACCESS_SECRET") && !text.contains("SYNTHETIC_REFRESH_SECRET")
        );
    }
    let status = request(&socket, "status").await;
    assert_eq!(status["result"]["probe_failures"], json!([]));
    let read = request(&socket, "pace_capacity").await;
    assert!(
        read["result"]["providers"][0]
            .get("probe_failures")
            .is_none()
    );
    assert!(!read.to_string().contains("LOGGED OUT"));
    stop(&mut child).await;
}

/// Builds a synthetic `pace_capacity` reply with one codex model window.
fn pace_capacity_reply(state: &str, remaining: f64) -> Value {
    let window = json!({"window":"five_hour","label":"5h","scope":"shared",
        "pace_state":state,"reason_code":"on_pace","remaining_percent":remaining,
        "effective_remaining_percent":remaining,"reserve_adjusted":false,"last_remaining_percent":remaining,"reset_at":2000.0,"observed_at":990.0,
        "valid_until":1900.0,"period_seconds":18000.0,"period_basis":"standard",
        "time_share":0.1,"even_remaining_percent":10.0,"pace_ratio":remaining / 10.0,
        "surplus_pp":remaining - 10.0,"burn_percent_per_hour":null,"projected_left_pp":null,
        "projection_status":"insufficient_history","decision_basis":"balance_only",
        "runout_at":null,"base_score":1.0});
    json!({"version":1,"result":{"schema_version":1,"pace_policy_version":1,
    "source_epoch":"e","revision":1,"config_revision":"c","priority_revision":0,
    "evaluated_at":1000.0,"reevaluate_at":1300.0,
    "coverage":{"state":"complete","incomplete":false},"providers":[{"provider":"codex",
        "score":1.0,"pace_state":state,"eligibility":"eligible","models":[{
        "model":"gpt","native_model":"gpt","pace_state":state,"eligibility":"eligible",
        "reason_code":"on_pace","base_score":1.0,"effective_multiplier":1.0,
        "effective_score":1.0,"binding_window":window,"valid_until":1300.0,
        "reserve":null,"priority_expires_at":null,"evidence":"fresh",
        "newest_observed_at":990.0,"windows":[window]
    }]}]}})
}

/// Runs the real hook CLI with an isolated XDG state home and returns stdout.
async fn hook_cli(state_home: &Path, host: &str, socket: &Path, input: &[u8]) -> String {
    let mut child = Command::new(binary())
        .args(["hook", "context", "--host", host, "--socket"])
        .arg(socket)
        .env("XDG_STATE_HOME", state_home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).await.unwrap();
    let output = child.wait_with_output().await.unwrap();
    assert!(output.status.success() && output.stderr.is_empty());
    String::from_utf8(output.stdout).unwrap()
}

/// Checks that one hook envelope carries the bounded single-line outage notice.
fn assert_outage_notice(output: &str) {
    let envelope: Value = serde_json::from_str(output).unwrap();
    let context = envelope["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    let stamp = context.strip_prefix("Quota unavailable since ").unwrap();
    assert_eq!(stamp.len(), 6);
    assert!(stamp.ends_with('Z') && !stamp.contains('\n'));
}

/// Builds one synthetic `bridge.pull.v1` UserPromptSubmit request.
fn pull_request(mode: &str, host: &str, session: &str) -> Value {
    let harness = if host == "claude" {
        "claude-code"
    } else {
        "codex"
    };
    json!({
        "protocol":"bridge.pull.v1",
        "request_id":"ev-pull-test",
        "mode":mode,
        "deadline_ms":1000,
        "max_bytes":4096,
        "event":{"name":"UserPromptSubmit"},
        "actor":{
            "address":format!("local/{harness}/store/{session}"),
            "harness":harness,
            "role":"root",
            "context_gen":1
        },
        "native":{"session_id":session,"hook_event_name":"UserPromptSubmit"}
    })
}

/// Builds one synthetic `bridge.pull.v1` SessionStart request.
fn session_start_request(mode: &str, host: &str, session: &str, source: Option<&str>) -> Value {
    let mut request = pull_request(mode, host, session);
    request["event"]["name"] = json!("SessionStart");
    request["native"]["hook_event_name"] = json!("SessionStart");
    if let Some(source) = source {
        request["event"]["source"] = json!(source);
        request["native"]["source"] = json!(source);
    }
    request
}

/// Runs the real `hook bridge-pull` CLI without asserting its exit status.
async fn bridge_pull_raw(
    state_home: &Path,
    host: &str,
    socket: &Path,
    request: &Value,
) -> std::process::Output {
    let frame = serde_json::to_string(request).unwrap();
    let mut child = Command::new(binary())
        .args(["hook", "bridge-pull", "--host", host, "--socket"])
        .arg(socket)
        .env("XDG_STATE_HOME", state_home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{frame}\n").as_bytes())
        .await
        .unwrap();
    child.wait_with_output().await.unwrap()
}

/// Runs the real `hook bridge-pull` CLI and validates one protocol reply.
async fn bridge_pull(state_home: &Path, host: &str, socket: &Path, request: &Value) -> Value {
    let frame = serde_json::to_string(request).unwrap();
    let output = bridge_pull_raw(state_home, host, socket, request).await;
    assert!(output.status.success() && output.stderr.is_empty());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.ends_with('\n'));
    assert!(!stdout.contains("additionalContext"), "{stdout}");
    let reply_frame = stdout.strip_suffix('\n').unwrap();
    assert!(!reply_frame.contains('\n'));
    let decoded = bridge_protocol::pull::decode_pull_request(frame.as_bytes()).unwrap();
    bridge_protocol::pull::decode_pull_reply(reply_frame.as_bytes(), &decoded).unwrap();
    serde_json::from_str(reply_frame).unwrap()
}

/// Answers queued synthetic RPC requests on a bound test listener.
fn spawn_service(
    listener: tokio::net::UnixListener,
    exchanges: Vec<(&'static str, Value)>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        for (method, result) in exchanges {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&line).unwrap()["method"],
                method
            );
            stream
                .write_all(format!("{result}\n").as_bytes())
                .await
                .unwrap();
        }
    })
}

/// Checks a safe unavailable reply carries no items or cookie update.
fn assert_pull_unavailable(reply: &Value, code: &str) {
    assert_eq!(reply["status"], "unavailable", "{reply}");
    assert!(reply.get("items").is_none(), "{reply}");
    assert!(reply.get("cookie").is_none(), "{reply}");
    assert_eq!(reply["diag"]["code"], code, "{reply}");
}

/// Checks an empty reply keeps the stored cookie unchanged.
fn assert_pull_empty(reply: &Value) {
    assert_eq!(reply["status"], "empty", "{reply}");
    assert!(reply.get("items").is_none(), "{reply}");
    assert!(reply.get("cookie").is_none(), "{reply}");
}

/// Returns the single item text and asserts its kind.
fn pull_item<'a>(reply: &'a Value, kind: &str) -> &'a str {
    assert_eq!(reply["status"], "ok", "{reply}");
    let items = reply["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{reply}");
    assert_eq!(items[0]["kind"], kind, "{reply}");
    items[0]["text"].as_str().unwrap()
}

/// Checks a cookie is a full lowercase hex digest under the quota prefix.
fn assert_quota_cookie(cookie: &str) -> &str {
    let digest = cookie.strip_prefix("q:").unwrap();
    assert_eq!(digest.len(), 64);
    assert!(
        digest
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    );
    cookie
}

/// Checks the bounded single-line outage notice without a fixed wall time.
fn assert_pull_outage_text(text: &str) {
    let stamp = text.strip_prefix("Quota unavailable since ").unwrap();
    assert_eq!(stamp.len(), 6);
    assert!(stamp.ends_with('Z') && !stamp.contains('\n'));
}

/// Without a reachable service the hook prints nothing and still exits successfully.
#[tokio::test]
async fn hook_context_is_silent_without_service() {
    let root = tempfile::tempdir().unwrap();
    for args in [
        vec!["hook", "context"],
        vec!["hook", "context", "--max-chars", "0"],
    ] {
        let output = Command::new(binary())
            .args(&args)
            .arg("--socket")
            .arg(root.path().join("absent.sock"))
            .stdin(Stdio::null())
            .output()
            .await
            .unwrap();
        assert!(output.status.success());
        assert!(output.stdout.is_empty());
        assert!(output.stderr.is_empty());
    }
    let relative = Command::new(binary())
        .args(["hook", "context", "--socket", "relative.sock"])
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    assert!(relative.status.success());
    assert!(relative.stdout.is_empty());
}

/// Host lifecycle handling uses the real CLI, and SessionStart needs no live socket.
#[tokio::test]
async fn hook_context_reinjects_only_for_changed_session_context() {
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = root.path().join("q.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
    let legacy = json!({"version":1,"result":{"schema_version":1,"evaluated_at":1000.0,
        "coverage":{"state":"complete"},"providers":[{"provider":"codex","models":[{
            "model":"gpt","status":"available"}]}]}});
    let unsupported = json!({"version":1,"error":"unsupported_method"});
    let server = tokio::spawn(async move {
        for (method, result) in [
            ("pace_capacity", pace_capacity_reply("steady", 63.0)),
            ("pace_capacity", pace_capacity_reply("steady", 69.0)),
            ("pace_capacity", pace_capacity_reply("steady", 70.0)),
            ("pace_capacity", pace_capacity_reply("burn", 70.0)),
            ("pace_capacity", pace_capacity_reply("burn", 70.0)),
            ("pace_capacity", pace_capacity_reply("burn", 70.0)),
            ("pace_capacity", pace_capacity_reply("burn", 70.0)),
            ("pace_capacity", pace_capacity_reply("burn", 70.0)),
            ("pace_capacity", unsupported),
            ("capacity", legacy),
        ] {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&line).unwrap()["method"],
                method
            );
            stream
                .write_all(format!("{result}\n").as_bytes())
                .await
                .unwrap();
        }
    });
    let prompt = br#"{"session_id":"example","hook_event_name":"UserPromptSubmit"}"#;
    assert!(
        hook_cli(root.path(), "codex", &socket, prompt)
            .await
            .contains("steady 5h 63%")
    );
    assert!(
        hook_cli(root.path(), "codex", &socket, prompt)
            .await
            .is_empty()
    );
    assert!(
        hook_cli(root.path(), "codex", &socket, prompt)
            .await
            .contains("steady 5h 70%")
    );
    assert!(
        hook_cli(root.path(), "codex", &socket, prompt)
            .await
            .contains("1.000 burn 5h 70%")
    );
    let absent = root.path().join("absent.sock");
    assert!(
        hook_cli(root.path(), "claude", &absent, prompt)
            .await
            .is_empty()
    );
    let outage = hook_cli(root.path(), "codex", &absent, prompt).await;
    assert_outage_notice(&outage);
    assert!(
        hook_cli(root.path(), "codex", &absent, prompt)
            .await
            .is_empty()
    );
    assert!(
        hook_cli(root.path(), "codex", &socket, prompt)
            .await
            .contains("1.000 burn 5h 70%")
    );
    let compact =
        br#"{"session_id":"example","hook_event_name":"SessionStart","source":"compact"}"#;
    let absent = root.path().join("absent.sock");
    assert!(
        hook_cli(root.path(), "codex", &absent, compact)
            .await
            .is_empty()
    );
    assert!(
        hook_cli(root.path(), "codex", &absent, prompt)
            .await
            .contains("Quota unavailable since ")
    );
    assert!(
        hook_cli(root.path(), "codex", &absent, compact)
            .await
            .is_empty()
    );
    assert!(
        hook_cli(root.path(), "codex", &absent, prompt)
            .await
            .is_empty()
    );
    assert!(
        hook_cli(root.path(), "codex", &socket, prompt)
            .await
            .contains("1.000 burn 5h 70%")
    );
    assert!(
        hook_cli(root.path(), "claude", &socket, prompt)
            .await
            .contains("Quota update")
    );
    assert!(
        hook_cli(root.path(), "codex", &socket, b"invalid json")
            .await
            .contains("Quota update")
    );
    // An older service without the pace read yields the labeled legacy order.
    let fallback = hook_cli(root.path(), "codex", &socket, prompt).await;
    assert!(
        fallback.contains("Quota pace unavailable (service lacks pace_capacity)"),
        "{fallback}"
    );
    assert!(fallback.contains("codex: gpt available"), "{fallback}");
    tokio::time::timeout(Duration::from_secs(1), server)
        .await
        .unwrap()
        .unwrap();
}

/// Lifecycle sources refresh only their own session; startup and outages stay quiet.
#[tokio::test]
async fn hook_context_lifecycle_sources_and_sessions_stay_isolated() {
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = root.path().join("q.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
    let reply = pace_capacity_reply("steady", 63.0);
    let server = tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&line).unwrap()["method"],
                "pace_capacity"
            );
            stream
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
        }
    });
    let prompt = |session: &str| {
        json!({"session_id": session, "hook_event_name": "UserPromptSubmit"})
            .to_string()
            .into_bytes()
    };
    let lifecycle = |session: &str, source: &str| {
        json!({"session_id": session, "hook_event_name": "SessionStart", "source": source})
            .to_string()
            .into_bytes()
    };
    let alpha = prompt("alpha");
    let beta = prompt("beta");
    let startup = lifecycle("alpha", "startup");
    let compact = lifecycle("alpha", "compact");
    let clear = lifecycle("alpha", "clear");
    let resume = lifecycle("alpha", "resume");
    let absent = root.path().join("absent.sock");
    // First unavailable is silent per session; a delivered digest stays per session.
    assert!(
        hook_cli(root.path(), "codex", &absent, &alpha)
            .await
            .is_empty()
    );
    assert!(
        hook_cli(root.path(), "codex", &absent, &beta)
            .await
            .is_empty()
    );
    assert!(
        hook_cli(root.path(), "codex", &socket, &beta)
            .await
            .contains("steady 5h 63%")
    );
    assert!(
        hook_cli(root.path(), "codex", &socket, &alpha)
            .await
            .contains("steady 5h 63%")
    );
    assert!(
        hook_cli(root.path(), "codex", &socket, &alpha)
            .await
            .is_empty()
    );
    // Startup leaves the delivered digest intact; compact invalidates it once.
    assert!(
        hook_cli(root.path(), "codex", &absent, &startup)
            .await
            .is_empty()
    );
    assert!(
        hook_cli(root.path(), "codex", &socket, &alpha)
            .await
            .is_empty()
    );
    assert!(
        hook_cli(root.path(), "codex", &absent, &compact)
            .await
            .is_empty()
    );
    assert!(
        hook_cli(root.path(), "codex", &socket, &alpha)
            .await
            .contains("steady 5h 63%")
    );
    assert!(
        hook_cli(root.path(), "codex", &socket, &alpha)
            .await
            .is_empty()
    );
    // Clear and resume each invalidate the same unchanged digest.
    assert!(
        hook_cli(root.path(), "codex", &absent, &clear)
            .await
            .is_empty()
    );
    assert!(
        hook_cli(root.path(), "codex", &socket, &alpha)
            .await
            .contains("steady 5h 63%")
    );
    assert!(
        hook_cli(root.path(), "codex", &absent, &resume)
            .await
            .is_empty()
    );
    assert!(
        hook_cli(root.path(), "codex", &socket, &alpha)
            .await
            .contains("steady 5h 63%")
    );
    // Alpha's invalidations do not refresh beta.
    assert!(
        hook_cli(root.path(), "codex", &socket, &beta)
            .await
            .is_empty()
    );
    // An outage reports once per session and never across clear or compact.
    let outage = hook_cli(root.path(), "codex", &absent, &beta).await;
    assert_outage_notice(&outage);
    assert!(
        hook_cli(root.path(), "codex", &absent, &beta)
            .await
            .is_empty()
    );
    for source in [lifecycle("beta", "clear"), lifecycle("beta", "compact")] {
        assert!(
            hook_cli(root.path(), "codex", &absent, &source)
                .await
                .is_empty()
        );
        assert!(
            hook_cli(root.path(), "codex", &absent, &beta)
                .await
                .is_empty()
        );
    }
    // Beta's outage leaves alpha's delivered digest unchanged and suppressed.
    assert!(
        hook_cli(root.path(), "codex", &socket, &alpha)
            .await
            .is_empty()
    );
    // Recovery with the unchanged digest re-emits exactly once.
    assert!(
        hook_cli(root.path(), "codex", &socket, &beta)
            .await
            .contains("steady 5h 63%")
    );
    assert!(
        hook_cli(root.path(), "codex", &socket, &beta)
            .await
            .is_empty()
    );
    server.abort();
}

/// Bridge Pull tracks changes only through cookies in both modes and hosts,
/// ignores the legacy ledger, and re-emits once after outage or refresh.
#[tokio::test]
async fn hook_bridge_pull_uses_cookies_without_legacy_ledger_state() {
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = root.path().join("q.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
    let legacy = json!({"version":1,"result":{"schema_version":1,"evaluated_at":1000.0,
        "coverage":{"state":"complete"},"providers":[{"provider":"codex","models":[{
            "model":"gpt","status":"available"}]}]}});
    let unsupported = json!({"version":1,"error":"unsupported_method"});
    let server = spawn_service(
        listener,
        vec![
            ("pace_capacity", pace_capacity_reply("steady", 63.0)),
            ("pace_capacity", pace_capacity_reply("steady", 63.0)),
            ("pace_capacity", pace_capacity_reply("steady", 63.0)),
            ("pace_capacity", pace_capacity_reply("steady", 69.0)),
            ("pace_capacity", pace_capacity_reply("steady", 63.0)),
            ("pace_capacity", pace_capacity_reply("steady", 70.0)),
            ("pace_capacity", pace_capacity_reply("steady", 70.0)),
            ("pace_capacity", pace_capacity_reply("steady", 70.0)),
            ("pace_capacity", pace_capacity_reply("steady", 70.0)),
            ("pace_capacity", unsupported),
            ("capacity", legacy),
        ],
    );
    let legacy_prompt = br#"{"session_id":"s1","hook_event_name":"UserPromptSubmit"}"#;
    assert!(
        hook_cli(root.path(), "codex", &socket, legacy_prompt)
            .await
            .contains("steady 5h 63%")
    );
    let ledger = root.path().join("agent-quota/hook/sessions.json");
    let saved = std::fs::read(&ledger).unwrap();
    let mut first = pull_request("deliver", "codex", "s1");
    first["native"]["tool_input"] = json!({"secret":"SYNTHETIC_PULL_SECRET"});
    let delivered = bridge_pull(root.path(), "codex", &socket, &first).await;
    let delivered_text = pull_item(&delivered, "quota.capacity");
    assert!(delivered_text.contains("steady 5h 63%"));
    let q63 = delivered["cookie"].as_str().unwrap().to_owned();
    assert_quota_cookie(&q63);
    assert!(!delivered_text.contains(&q63));
    assert!(!delivered.to_string().contains("SYNTHETIC_PULL_SECRET"));
    let shadow_request = pull_request("shadow", "claude", "s1");
    let shadow = bridge_pull(root.path(), "claude", &socket, &shadow_request).await;
    assert_eq!(shadow["status"], delivered["status"]);
    assert_eq!(shadow["items"], delivered["items"]);
    assert_eq!(shadow["cookie"], delivered["cookie"]);
    assert_eq!(std::fs::read(&ledger).unwrap(), saved);
    let absent = root.path().join("absent.sock");
    let old_deliver = pull_request("deliver", "codex", "s1");
    assert_pull_empty(&bridge_pull(root.path(), "codex", &absent, &old_deliver).await);
    let old_shadow = pull_request("shadow", "codex", "s1");
    assert_pull_empty(&bridge_pull(root.path(), "codex", &absent, &old_shadow).await);
    let with_prior = |cookie: Option<&str>, same_context: bool| {
        let mut request = pull_request("deliver", "codex", "s1");
        if let Some(cookie) = cookie {
            request["last_delivered"] = json!({"cookie": cookie, "same_context": same_context});
        }
        request
    };
    // Steady 69 shares the 10-point digest bucket with steady 63.
    assert_pull_empty(
        &bridge_pull(root.path(), "codex", &socket, &with_prior(Some(&q63), true)).await,
    );
    assert_eq!(std::fs::read(&ledger).unwrap(), saved);
    let refreshed = bridge_pull(
        root.path(),
        "codex",
        &socket,
        &with_prior(Some(&q63), false),
    )
    .await;
    assert!(pull_item(&refreshed, "quota.capacity").contains("steady 5h 63%"));
    assert_eq!(refreshed["cookie"], q63.as_str());
    let changed = bridge_pull(root.path(), "codex", &socket, &with_prior(Some(&q63), true)).await;
    assert!(pull_item(&changed, "quota.capacity").contains("steady 5h 70%"));
    let q70 = changed["cookie"].as_str().unwrap().to_owned();
    assert_quota_cookie(&q70);
    assert_ne!(q70, q63);
    assert_pull_empty(
        &bridge_pull(root.path(), "codex", &socket, &with_prior(Some(&q70), true)).await,
    );
    for same_context in [false, true] {
        let outage = bridge_pull(
            root.path(),
            "codex",
            &absent,
            &with_prior(Some(&q70), same_context),
        )
        .await;
        assert_pull_outage_text(pull_item(&outage, "quota.unavailable"));
        assert_eq!(outage["cookie"], "u");
    }
    let mut u_refresh = pull_request("deliver", "codex", "s1");
    u_refresh["last_delivered"] = json!({"cookie":"u","same_context":false});
    assert_pull_empty(&bridge_pull(root.path(), "codex", &absent, &u_refresh).await);
    let mut absent_refresh = pull_request("deliver", "codex", "s1");
    absent_refresh["last_delivered"] = json!({"same_context":false});
    assert_pull_empty(&bridge_pull(root.path(), "codex", &absent, &absent_refresh).await);
    let recovered = bridge_pull(root.path(), "codex", &socket, &with_prior(Some("u"), true)).await;
    assert!(pull_item(&recovered, "quota.capacity").contains("steady 5h 70%"));
    assert_eq!(recovered["cookie"], q70.as_str());
    assert_pull_empty(
        &bridge_pull(root.path(), "codex", &socket, &with_prior(Some(&q70), true)).await,
    );
    // An older service falls back to the labeled legacy capacity order.
    let mut fallback_request = pull_request("deliver", "codex", "s2");
    fallback_request["native"]["tool_input"] = json!({"secret":"SYNTHETIC_PULL_SECRET"});
    let fallback = bridge_pull(root.path(), "codex", &socket, &fallback_request).await;
    let fallback_text = pull_item(&fallback, "quota.capacity");
    assert!(
        fallback_text.contains("Quota pace unavailable (service lacks pace_capacity)"),
        "{fallback_text}"
    );
    assert!(
        fallback_text.contains("codex: gpt available"),
        "{fallback_text}"
    );
    assert_quota_cookie(fallback["cookie"].as_str().unwrap());
    assert!(!fallback.to_string().contains("SYNTHETIC_PULL_SECRET"));
    assert_eq!(std::fs::read(&ledger).unwrap(), saved);
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}

/// Bridge Pull answers SessionStart refreshes with the shared prompt cookie rules.
#[tokio::test]
async fn hook_bridge_pull_answers_session_start_and_shares_cookie_rules() {
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = root.path().join("q.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut exchanges = Vec::new();
    for _ in 0..6 {
        exchanges.push(("pace_capacity", pace_capacity_reply("steady", 63.0)));
    }
    for _ in 0..4 {
        exchanges.push(("pace_capacity", pace_capacity_reply("steady", 70.0)));
    }
    exchanges.push(("pace_capacity", pace_capacity_reply("steady", 63.0)));
    let server = spawn_service(listener, exchanges);
    let absent = root.path().join("absent.sock");
    let mut delivered_start: Option<Value> = None;
    for source in ["compact", "clear", "resume"] {
        let request = session_start_request("deliver", "codex", "s1", Some(source));
        let reply = bridge_pull(root.path(), "codex", &socket, &request).await;
        assert!(
            pull_item(&reply, "quota.capacity").contains("steady 5h 63%"),
            "{source}: {reply}"
        );
        assert_quota_cookie(reply["cookie"].as_str().unwrap());
        if let Some(delivered) = &delivered_start {
            assert_eq!(reply["status"], delivered["status"], "{source}");
            assert_eq!(reply["items"], delivered["items"], "{source}");
            assert_eq!(reply["cookie"], delivered["cookie"], "{source}");
        } else {
            delivered_start = Some(reply);
        }
    }
    let delivered_start = delivered_start.expect("first SessionStart reply");
    let q63 = delivered_start["cookie"].as_str().unwrap().to_owned();
    for (source, label) in [
        (Some("startup"), "startup"),
        (None, "missing"),
        (Some("refresh"), "unknown"),
    ] {
        for mode in ["deliver", "shadow"] {
            let mut request = session_start_request(mode, "codex", "s1", source);
            request["last_delivered"] = json!({"cookie": q63, "same_context": true});
            let reply = bridge_pull(root.path(), "codex", &absent, &request).await;
            assert_pull_empty(&reply);
            assert_eq!(reply["diag"]["code"], "startup", "{label} {mode}: {reply}");
        }
    }
    let compact = session_start_request("deliver", "codex", "s2", Some("compact"));
    let reply = bridge_pull(root.path(), "codex", &socket, &compact).await;
    assert!(pull_item(&reply, "quota.capacity").contains("steady 5h 63%"));
    let q_compact = reply["cookie"].as_str().unwrap().to_owned();
    assert_eq!(q_compact, q63);
    let mut prompt = pull_request("deliver", "codex", "s2");
    prompt["last_delivered"] = json!({"cookie": q_compact, "same_context": true});
    let unchanged = bridge_pull(root.path(), "codex", &socket, &prompt).await;
    assert_pull_empty(&unchanged);
    assert_eq!(unchanged["diag"]["code"], "unchanged", "{unchanged}");
    let compact = session_start_request("deliver", "codex", "s3", Some("compact"));
    let reply = bridge_pull(root.path(), "codex", &socket, &compact).await;
    let q_compact = reply["cookie"].as_str().unwrap().to_owned();
    let mut prompt = pull_request("deliver", "codex", "s3");
    prompt["last_delivered"] = json!({"cookie": q_compact, "same_context": true});
    let changed = bridge_pull(root.path(), "codex", &socket, &prompt).await;
    assert!(pull_item(&changed, "quota.capacity").contains("steady 5h 70%"));
    let q70 = changed["cookie"].as_str().unwrap().to_owned();
    assert_ne!(q70, q_compact);
    let mut repeated = pull_request("deliver", "codex", "s3");
    repeated["last_delivered"] = json!({"cookie": q70, "same_context": true});
    let repeated_reply = bridge_pull(root.path(), "codex", &socket, &repeated).await;
    assert_pull_empty(&repeated_reply);
    assert_eq!(repeated_reply["diag"]["code"], "unchanged");
    let mut outage_start = session_start_request("deliver", "codex", "s3", Some("compact"));
    outage_start["last_delivered"] = json!({"cookie": q70, "same_context": false});
    let outage = bridge_pull(root.path(), "codex", &absent, &outage_start).await;
    assert_pull_outage_text(pull_item(&outage, "quota.unavailable"));
    assert_eq!(outage["cookie"], "u");
    let mut quiet_prompt = pull_request("deliver", "codex", "s3");
    quiet_prompt["last_delivered"] = json!({"cookie":"u","same_context":false});
    let quiet = bridge_pull(root.path(), "codex", &absent, &quiet_prompt).await;
    assert_pull_empty(&quiet);
    assert_eq!(quiet["diag"]["code"], "outage_quiet", "{quiet}");
    let mut quiet_start = session_start_request("deliver", "codex", "s3", Some("compact"));
    quiet_start["last_delivered"] = json!({"cookie":"u","same_context":false});
    let quiet_start = bridge_pull(root.path(), "codex", &absent, &quiet_start).await;
    assert_pull_empty(&quiet_start);
    assert_eq!(quiet_start["diag"]["code"], "outage_quiet", "{quiet_start}");
    let mut recover_start = session_start_request("deliver", "codex", "s3", Some("clear"));
    recover_start["last_delivered"] = json!({"cookie":"u","same_context":false});
    let recovered = bridge_pull(root.path(), "codex", &socket, &recover_start).await;
    assert!(pull_item(&recovered, "quota.capacity").contains("steady 5h 70%"));
    assert_eq!(recovered["cookie"], q70.as_str());
    let mut after_recovery = pull_request("deliver", "codex", "s3");
    after_recovery["last_delivered"] = json!({"cookie": q70, "same_context": true});
    let silent = bridge_pull(root.path(), "codex", &socket, &after_recovery).await;
    assert_pull_empty(&silent);
    assert_eq!(silent["diag"]["code"], "unchanged", "{silent}");
    let shadow = session_start_request("shadow", "codex", "s4", Some("resume"));
    let shadow_reply = bridge_pull(root.path(), "codex", &socket, &shadow).await;
    assert_eq!(shadow_reply["status"], delivered_start["status"]);
    assert_eq!(shadow_reply["items"], delivered_start["items"]);
    assert_eq!(shadow_reply["cookie"], delivered_start["cookie"]);
    assert!(!root.path().join("agent-quota").exists());
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}

/// Bridge Pull safely refuses mismatched boundaries, malformed cookies and
/// other read failures without writing state or reflecting input secrets.
#[tokio::test]
async fn hook_bridge_pull_refuses_invalid_boundaries_and_read_failures() {
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let absent = root.path().join("absent.sock");
    let mut base = pull_request("deliver", "codex", "s1");
    base["native"]["tool_input"] = json!({"secret":"SYNTHETIC_PULL_SECRET"});
    let denied = bridge_pull(root.path(), "claude", &absent, &base).await;
    assert_pull_unavailable(&denied, "harness_mismatch");
    assert!(!denied.to_string().contains("SYNTHETIC_PULL_SECRET"));
    let mut wrong_role = base.clone();
    wrong_role["actor"]["role"] = json!("child");
    assert_pull_unavailable(
        &bridge_pull(root.path(), "codex", &absent, &wrong_role).await,
        "not_root",
    );
    let mut wrong_event = base.clone();
    wrong_event["event"]["name"] = json!("PreToolUse");
    wrong_event["native"]["hook_event_name"] = json!("PreToolUse");
    assert_pull_unavailable(
        &bridge_pull(root.path(), "codex", &absent, &wrong_event).await,
        "unsupported_event",
    );
    let mut wrong_native_event = base.clone();
    wrong_native_event["native"]["hook_event_name"] = json!("SessionStart");
    assert_pull_unavailable(
        &bridge_pull(root.path(), "codex", &absent, &wrong_native_event).await,
        "event_mismatch",
    );
    let mut wrong_session = base.clone();
    wrong_session["native"]["session_id"] = json!("other");
    assert_pull_unavailable(
        &bridge_pull(root.path(), "codex", &absent, &wrong_session).await,
        "session_mismatch",
    );
    let mut missing_session = base.clone();
    missing_session["native"]
        .as_object_mut()
        .unwrap()
        .remove("session_id");
    assert_pull_unavailable(
        &bridge_pull(root.path(), "codex", &absent, &missing_session).await,
        "session_mismatch",
    );
    let start = session_start_request("deliver", "codex", "s1", Some("compact"));
    let mut child_start = start.clone();
    child_start["actor"]["role"] = json!("child");
    assert_pull_unavailable(
        &bridge_pull(root.path(), "codex", &absent, &child_start).await,
        "not_root",
    );
    assert_pull_unavailable(
        &bridge_pull(root.path(), "claude", &absent, &start).await,
        "harness_mismatch",
    );
    let mut wrong_start_session = start.clone();
    wrong_start_session["native"]["session_id"] = json!("other");
    assert_pull_unavailable(
        &bridge_pull(root.path(), "codex", &absent, &wrong_start_session).await,
        "session_mismatch",
    );
    let mut wrong_start_event = start.clone();
    wrong_start_event["native"]["hook_event_name"] = json!("UserPromptSubmit");
    assert_pull_unavailable(
        &bridge_pull(root.path(), "codex", &absent, &wrong_start_event).await,
        "event_mismatch",
    );
    for cookie in [
        "x".to_owned(),
        "q:".to_owned(),
        "q:short".to_owned(),
        "u:extra".to_owned(),
        "bad-cookie-SYNTHETIC".to_owned(),
        format!("q:{}", "A".repeat(64)),
    ] {
        let mut invalid = base.clone();
        invalid["last_delivered"] = json!({"cookie": cookie, "same_context": true});
        let reply = bridge_pull(root.path(), "codex", &absent, &invalid).await;
        assert_pull_unavailable(&reply, "invalid_cookie");
        assert!(!reply.to_string().contains(&cookie));
    }
    let socket = root.path().join("q.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
    let server = spawn_service(
        listener,
        vec![(
            "pace_capacity",
            json!({"version":1,"error":"invalid_request"}),
        )],
    );
    let failed = bridge_pull(root.path(), "codex", &socket, &base).await;
    assert_pull_unavailable(&failed, "service_error");
    assert!(!failed.to_string().contains("SYNTHETIC_PULL_SECRET"));
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
    let mut child = Command::new(binary())
        .args(["hook", "bridge-pull", "--host", "codex", "--socket"])
        .arg(&absent)
        .env("XDG_STATE_HOME", root.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"{\"protocol\":\"bridge.pull.v1\"}\n")
        .await
        .unwrap();
    let output = child.wait_with_output().await.unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty() && output.stderr.is_empty());
    assert!(!root.path().join("agent-quota").exists());
}

/// Bridge Pull refuses oversize UTF-8 text without truncating or advancing the
/// cookie, reports normal outage replies, and exits with the protocol watchdog
/// code when a blocked service read reaches the request deadline.
#[tokio::test]
async fn hook_bridge_pull_enforces_byte_budget_and_deadline() {
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = root.path().join("q.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
    let server = spawn_service(
        listener,
        vec![
            ("pace_capacity", pace_capacity_reply("steady", 63.0)),
            ("pace_capacity", pace_capacity_reply("steady", 63.0)),
            ("pace_capacity", pace_capacity_reply("steady", 70.0)),
            ("pace_capacity", pace_capacity_reply("steady", 63.0)),
            ("pace_capacity", pace_capacity_reply("steady", 70.0)),
        ],
    );
    let first_request = pull_request("deliver", "codex", "s1");
    let first = bridge_pull(root.path(), "codex", &socket, &first_request).await;
    let full_text = pull_item(&first, "quota.capacity").to_owned();
    let q63 = first["cookie"].as_str().unwrap().to_owned();
    assert_quota_cookie(&q63);
    let full_bytes = full_text.len();
    let full_chars = full_text.chars().count();
    assert!(
        full_bytes > full_chars,
        "fixture header carries multibyte text"
    );
    let exact_bytes = u32::try_from(full_bytes).unwrap();
    let mut exact_request = pull_request("deliver", "codex", "s1");
    exact_request["max_bytes"] = json!(exact_bytes);
    let exact = bridge_pull(root.path(), "codex", &socket, &exact_request).await;
    assert_eq!(pull_item(&exact, "quota.capacity"), full_text);
    assert_eq!(exact["cookie"], q63.as_str());
    let mut overflow_request = pull_request("deliver", "codex", "s1");
    overflow_request["max_bytes"] = json!(exact_bytes - 1);
    overflow_request["last_delivered"] = json!({"cookie": q63, "same_context": true});
    let overflow = bridge_pull(root.path(), "codex", &socket, &overflow_request).await;
    assert_pull_unavailable(&overflow, "budget_exceeded");
    let mut start_exact = session_start_request("deliver", "codex", "s1", Some("compact"));
    start_exact["max_bytes"] = json!(exact_bytes);
    let start_exact = bridge_pull(root.path(), "codex", &socket, &start_exact).await;
    assert_eq!(pull_item(&start_exact, "quota.capacity"), full_text);
    assert_eq!(start_exact["cookie"], q63.as_str());
    let mut start_overflow = session_start_request("deliver", "codex", "s1", Some("compact"));
    start_overflow["max_bytes"] = json!(exact_bytes - 1);
    start_overflow["last_delivered"] = json!({"cookie": q63, "same_context": true});
    let start_overflow = bridge_pull(root.path(), "codex", &socket, &start_overflow).await;
    assert_pull_unavailable(&start_overflow, "budget_exceeded");
    let absent = root.path().join("absent.sock");
    let mut notice_overflow = pull_request("deliver", "codex", "s1");
    notice_overflow["max_bytes"] = json!(10);
    notice_overflow["last_delivered"] = json!({"cookie": q63, "same_context": false});
    let notice_overflow = bridge_pull(root.path(), "codex", &absent, &notice_overflow).await;
    assert_pull_unavailable(&notice_overflow, "budget_exceeded");
    let mut outage_request = pull_request("deliver", "codex", "s1");
    outage_request["last_delivered"] = json!({"cookie": q63, "same_context": false});
    let outage = bridge_pull(root.path(), "codex", &absent, &outage_request).await;
    assert_pull_outage_text(pull_item(&outage, "quota.unavailable"));
    assert_eq!(outage["cookie"], "u");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
    let slow_socket = root.path().join("slow.sock");
    let slow_listener = tokio::net::UnixListener::bind(&slow_socket).unwrap();
    std::fs::set_permissions(&slow_socket, std::fs::Permissions::from_mode(0o600)).unwrap();
    let slow = tokio::spawn(async move {
        let (stream, _) = slow_listener.accept().await.unwrap();
        tokio::time::sleep(Duration::from_secs(3)).await;
        drop(stream);
    });
    let mut deadline_request = pull_request("deliver", "codex", "s1");
    deadline_request["deadline_ms"] = json!(50);
    deadline_request["last_delivered"] = json!({"cookie": q63, "same_context": false});
    let timed_out = tokio::time::timeout(
        Duration::from_secs(2),
        bridge_pull_raw(root.path(), "codex", &slow_socket, &deadline_request),
    )
    .await
    .expect("bridge-pull deadline");
    assert_eq!(
        timed_out.status.code(),
        Some(bridge_protocol::pull::PULL_DEADLINE_EXIT_CODE)
    );
    assert!(timed_out.stdout.is_empty() && timed_out.stderr.is_empty());
    slow.abort();
    assert!(!root.path().join("agent-quota").exists());
}

/// Bridge Pull matches the legacy 1899-character hook cap on a long multibyte
/// block without splitting lines or UTF-8, and refuses oversize bytes without
/// advancing the cookie.
#[tokio::test]
async fn hook_bridge_pull_matches_legacy_cap_on_long_multibyte_block() {
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = root.path().join("q.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut long = pace_capacity_reply("steady", 63.0);
    let template = long["result"]["providers"][0].clone();
    let providers = long["result"]["providers"].as_array_mut().unwrap();
    providers.clear();
    for index in 0..50 {
        let mut provider = template.clone();
        provider["provider"] = json!(format!("p{index:02}"));
        providers.push(provider);
    }
    let server = spawn_service(
        listener,
        vec![
            ("pace_capacity", long.clone()),
            ("pace_capacity", long.clone()),
            ("pace_capacity", long.clone()),
            ("pace_capacity", long.clone()),
            ("pace_capacity", long.clone()),
        ],
    );
    let legacy_state = root.path().join("legacy-state");
    std::fs::create_dir(&legacy_state).unwrap();
    std::fs::set_permissions(&legacy_state, std::fs::Permissions::from_mode(0o700)).unwrap();
    let prompt = br#"{"session_id":"legacy","hook_event_name":"UserPromptSubmit"}"#;
    let output = hook_cli(&legacy_state, "codex", &socket, prompt).await;
    let envelope: Value = serde_json::from_str(&output).unwrap();
    let legacy = envelope["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap()
        .to_owned();
    const HOOK_DEFAULT_CHARS: usize = 1899;
    assert!(
        legacy.chars().count() <= HOOK_DEFAULT_CHARS,
        "{}",
        legacy.chars().count()
    );
    assert!(legacy.len() > HOOK_DEFAULT_CHARS);
    let lines: Vec<_> = legacy.lines().collect();
    assert!(lines.last().unwrap().starts_with("More providers omitted;"));
    assert!(
        lines[lines.len() - 2].starts_with('p') && lines[lines.len() - 2].contains(" · "),
        "{}",
        lines[lines.len() - 2]
    );
    assert!(
        lines[1..lines.len() - 1]
            .iter()
            .all(|line| line.starts_with('p') && line.contains(" · ") && line.ends_with(')'))
    );
    let mut request = pull_request("deliver", "codex", "s1");
    request["max_bytes"] = json!(65536);
    let wide = bridge_pull(root.path(), "codex", &socket, &request).await;
    assert_eq!(pull_item(&wide, "quota.capacity"), legacy);
    let cookie = wide["cookie"].as_str().unwrap().to_owned();
    assert_quota_cookie(&cookie);
    let exact_bytes = u32::try_from(legacy.len()).unwrap();
    request["max_bytes"] = json!(exact_bytes);
    let exact = bridge_pull(root.path(), "codex", &socket, &request).await;
    assert_eq!(pull_item(&exact, "quota.capacity"), legacy);
    assert_eq!(exact["cookie"], cookie.as_str());
    // The character cap alone fits, but the UTF-8 byte count exceeds the same budget.
    request["max_bytes"] = json!(HOOK_DEFAULT_CHARS);
    request["last_delivered"] = json!({"cookie":"u","same_context":true});
    let overflow = bridge_pull(root.path(), "codex", &socket, &request).await;
    assert_pull_unavailable(&overflow, "budget_exceeded");
    let mut short = pull_request("deliver", "codex", "s1");
    short["max_bytes"] = json!(10);
    let short = bridge_pull(root.path(), "codex", &socket, &short).await;
    assert_pull_empty(&short);
    assert_eq!(short["diag"]["code"], "empty");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
    assert!(!root.path().join("agent-quota").exists());
}

/// Runs the real `priority` CLI against the test service and returns its exit code and JSON.
async fn priority_cli(socket: &Path, args: &[&str]) -> (i32, Value, String) {
    let output = Command::new(binary())
        .arg("priority")
        .arg(args[0])
        .arg("--socket")
        .arg(socket)
        .args(&args[1..])
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    let value = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
    (
        output.status.code().unwrap(),
        value,
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// Runs the real `plan` CLI against the test service and returns its exit code and JSON.
async fn plan_cli(socket: &Path, args: &[&str]) -> (i32, Value, String) {
    let output = Command::new(binary())
        .arg("plan")
        .arg(args[0])
        .arg("--socket")
        .arg(socket)
        .args(&args[1..])
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    let value = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
    (
        output.status.code().unwrap(),
        value,
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// Plan prices over the socket and CLI, with the priority writers: a set reaches
/// both snapshots, a stale revision conflicts, and every change is audited.
#[tokio::test]
async fn plan_cli_sets_conflicts_and_audits() {
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let home = root.path().join("home");
    let config = root.path().join("config.toml");
    let socket = root.path().join("quota.sock");
    // SAFETY: geteuid has no pointer arguments or preconditions.
    let uid = unsafe { libc::geteuid() };
    std::fs::write(
        &config,
        format!(
            r#"
interval_seconds = 60
[[sources]]
account = "fixture"
provider = "codex"
auth_family = "openai"
credential = "file:/synthetic/must-not-be-read"
limits_source = "none"
models = [{{ id = "model-a" }}]
[sources.harness]
id = "codex"
binary = "/bin/true"
[priority]
writer_uids = [{uid}]
"#
        ),
    )
    .unwrap();
    let mut child = start(&home, &config, &socket);
    wait_for(&socket, "status", |value| {
        value["result"]["status"] == "running"
    })
    .await;

    let (code, list, _) = plan_cli(&socket, &["list"]).await;
    assert_eq!(code, 0);
    assert_eq!(list["plan_revision"], 0);
    assert_eq!(list["can_write"], true);
    assert_eq!(list["accounts"], json!([{"account":"fixture","plan":null}]));
    let before = request(&socket, "snapshot").await;
    assert_eq!(before["result"]["accounts"][0].get("plan"), None);
    let (code, set, _) = plan_cli(
        &socket,
        &[
            "set",
            "--account",
            "fixture",
            "--price-usd",
            "200",
            "--note",
            "Max",
        ],
    )
    .await;
    assert_eq!(code, 0, "{set}");
    assert_eq!(set["status"], "applied");
    assert_eq!(set["plan_revision"], 1);
    assert_eq!(set["plan"]["price_usd"], 200.0);
    assert_eq!(set["plan"]["period"], "month");
    let plan = json!({"price_usd":200.0,"period":"month","set_at":set["plan"]["set_at"],
        "revision":1});
    let snapshot = request(&socket, "snapshot").await;
    assert_eq!(snapshot["result"]["accounts"][0]["plan"], plan);
    let pace = request(&socket, "pace_snapshot").await;
    assert_eq!(pace["result"]["accounts"][0]["plan"], plan);

    let (code, conflict, _) = plan_cli(
        &socket,
        &[
            "set",
            "--account",
            "fixture",
            "--price-usd",
            "100",
            "--expected-revision",
            "0",
        ],
    )
    .await;
    assert_eq!(code, 2);
    assert_eq!(conflict["status"], "conflict");
    assert_eq!(conflict["plan_revision"], 1);
    let (code, _, stderr) = plan_cli(&socket, &["clear", "--account", "missing"]).await;
    assert_eq!(code, 1);
    assert!(stderr.contains("unknown_account"), "{stderr}");
    let (code, cleared, _) = plan_cli(&socket, &["clear", "--account", "fixture"]).await;
    assert_eq!(code, 0);
    assert_eq!(cleared["plan_revision"], 2);
    assert_eq!(cleared["previous"]["price_usd"], 200.0);
    let after = request(&socket, "snapshot").await;
    assert_eq!(after["result"]["accounts"][0].get("plan"), None);

    let (code, audit, _) = plan_cli(&socket, &["audit", "--limit", "1"]).await;
    assert_eq!(code, 0);
    assert_eq!(audit["entries"][0]["action"], "clear");
    assert_eq!(audit["entries"][0]["actor_uid"], uid);
    let before = audit["next_before"].as_i64().unwrap().to_string();
    let (_, older, _) = plan_cli(&socket, &["audit", "--before", &before]).await;
    assert_eq!(older["entries"][0]["action"], "set");
    assert_eq!(older["entries"][0]["new"]["note"], "Max");
    assert_eq!(older["next_before"], Value::Null);
    stop(&mut child).await;
}

/// Owner priority over the socket and CLI: an exclusion blocks the provider in the
/// pace order at once, a stale revision conflicts, and every change is audited.
#[tokio::test]
async fn priority_cli_excludes_conflicts_and_audits() {
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let home = root.path().join("home");
    let config = root.path().join("config.toml");
    let socket = root.path().join("quota.sock");
    // SAFETY: geteuid has no pointer arguments or preconditions.
    let uid = unsafe { libc::geteuid() };
    std::fs::write(
        &config,
        format!(
            r#"
interval_seconds = 60
[[sources]]
account = "fixture"
provider = "codex"
auth_family = "openai"
credential = "file:/synthetic/must-not-be-read"
limits_source = "none"
models = [{{ id = "model-a" }}]
[sources.harness]
id = "codex"
binary = "/bin/true"
[priority]
writer_uids = [{uid}]
"#
        ),
    )
    .unwrap();
    let mut child = start(&home, &config, &socket);
    wait_for(&socket, "status", |value| {
        value["result"]["status"] == "running"
    })
    .await;

    let (code, list, _) = priority_cli(&socket, &["list"]).await;
    assert_eq!(code, 0);
    assert_eq!(list["priority_revision"], 0);
    assert_eq!(list["can_write"], true);
    assert_eq!(
        list["providers"],
        json!([{"provider":"codex","until_reset_at":null}])
    );
    // No fresh reset: `until_reset` cannot be captured.
    let (code, _, stderr) = priority_cli(
        &socket,
        &[
            "set",
            "--provider",
            "codex",
            "--excluded",
            "--expiry",
            "until_reset",
        ],
    )
    .await;
    assert_eq!(code, 1);
    assert!(stderr.contains("reset_unavailable"), "{stderr}");
    let (code, set, _) = priority_cli(
        &socket,
        &[
            "set",
            "--provider",
            "codex",
            "--excluded",
            "--expiry",
            "forever",
            "--reason",
            "не использовать",
        ],
    )
    .await;
    assert_eq!(code, 0, "{set}");
    assert_eq!(set["status"], "applied");
    assert_eq!(set["priority_revision"], 1);
    assert_eq!(set["rule"]["reason"], "не использовать");
    let capacity = request(&socket, "pace_capacity").await;
    let capacity = &capacity["result"];
    assert_eq!(capacity["priority_revision"], 1);
    assert_eq!(capacity["providers"][0]["eligibility"], "blocked");
    assert_eq!(
        capacity["providers"][0]["models"][0]["reason_code"],
        "owner_excluded"
    );

    let (code, conflict, _) = priority_cli(
        &socket,
        &[
            "set",
            "--provider",
            "codex",
            "--multiplier",
            "2",
            "--expiry",
            "day",
            "--expected-revision",
            "0",
        ],
    )
    .await;
    assert_eq!(code, 2);
    assert_eq!(conflict["status"], "conflict");
    assert_eq!(conflict["priority_revision"], 1);
    let (code, _, stderr) = priority_cli(
        &socket,
        &[
            "set",
            "--provider",
            "glm",
            "--multiplier",
            "2",
            "--expiry",
            "day",
        ],
    )
    .await;
    assert_eq!(code, 1);
    assert!(stderr.contains("unknown_provider"), "{stderr}");
    let (code, cleared, _) = priority_cli(&socket, &["clear", "--provider", "codex"]).await;
    assert_eq!(code, 0);
    assert_eq!(cleared["priority_revision"], 2);
    assert_eq!(cleared["previous"]["excluded"], true);

    let (code, audit, _) = priority_cli(&socket, &["audit", "--limit", "1"]).await;
    assert_eq!(code, 0);
    assert_eq!(audit["entries"][0]["action"], "clear");
    assert_eq!(audit["entries"][0]["actor_uid"], uid);
    let before = audit["next_before"].as_i64().unwrap().to_string();
    let (_, older, _) = priority_cli(&socket, &["audit", "--before", &before]).await;
    assert_eq!(older["entries"][0]["action"], "set");
    assert_eq!(older["entries"][0]["new"]["excluded"], true);
    assert_eq!(older["next_before"], Value::Null);
    stop(&mut child).await;
}
