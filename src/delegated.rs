//! Credential-owner probes and broker-side verification of bounded, revision-fenced observations.
//!
//! This module never changes UID or filesystem permissions and never writes the quota store.
//! The operator launches the probe as the credential owner with the same nonsecret config bytes.

use crate::{
    collector,
    config::{ExecutionMode, Settings, SourceConfig},
    credentials,
    quota::{
        CollectorScope, MAX_OUTPUT_MODELS, MAX_OUTPUT_WINDOWS, NormalizedQuotaSnapshot,
        normalize_collector_output,
    },
    refresh,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    io::{self, Write},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

/// Maximum encoded observation envelope; transport callers must also bound bytes before decoding.
pub(crate) const MAX_ENVELOPE_BYTES: usize = 2 * 1024 * 1024;

/// Strict worker handoff; all scope claims must match the broker's current configuration.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    version: u8,
    config_revision: String,
    account: String,
    provider: String,
    source: String,
    observation: Value,
}

/// Verified quota facts and the configured runtime that owns their persistence.
pub(crate) struct Verified {
    /// Canonical provider from the broker's deduplicated collection plan.
    pub runtime: String,
    /// Stable source selected from the broker's validated configuration.
    pub source: String,
    /// Validated nonempty snapshot scoped exclusively by broker configuration.
    pub snapshot: NormalizedQuotaSnapshot,
}

/// Counts encoded JSON bytes without allocating another buffer or retaining rejected content.
struct ByteBudget(usize);

impl Write for ByteBudget {
    /// Rejects the first chunk that would exceed the remaining output budget.
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self
            .0
            .checked_sub(bytes.len())
            .ok_or(io::ErrorKind::InvalidData)?;
        Ok(bytes.len())
    }

    /// Counting has no buffered data to flush.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Selects one canonical planned external source without resolving any credential.
pub(crate) fn binding<'a>(
    settings: &'a Settings,
    account: &str,
    provider: &str,
    source: &str,
) -> Result<&'a SourceConfig, String> {
    let mut matches = settings.sources.iter().filter(|unit| {
        unit.execution == ExecutionMode::External
            && unit.account.as_str() == account
            && unit.provider == provider
            && unit.source().as_deref() == Some(source)
    });
    let unit = matches.next().ok_or("external_source_unavailable")?;
    if matches.next().is_some() {
        return Err("external_source_ambiguous".into());
    }
    Ok(unit)
}

/// Returns epoch seconds, refusing a host clock before the epoch without exposing OS errors.
pub(crate) fn now() -> Result<f64, String> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_secs_f64())
        .map_err(|_| "external_clock_invalid".into())
}

/// Runs one configured external collector under this process's UID and returns only verified facts.
///
/// Credentials exist only in private stdin; raw diagnostics and credential echoes never escape.
/// The supplied Claude collector's reserved exit codes become fixed failure reasons.
/// The existing collector owns bounded execution and child cleanup. The returned revision hashes
/// the exact config bytes read before collection, fencing changes while the worker is running.
pub(crate) async fn probe(
    config_path: &Path,
    home: &Path,
    account: &str,
    provider: &str,
    source: &str,
) -> Result<Value, String> {
    let settings = Settings::load(config_path)?;
    let unit = binding(&settings, account, provider, source)?;
    // Only an opted-in Claude login near expiry starts its own CLI here.
    refresh::renew_if_due(unit, home, now()?).await?;
    let context = unit.context(now()?).map_err(|code| {
        if code == credentials::CREDENTIAL_EXPIRED || code == credentials::CREDENTIAL_LOGGED_OUT {
            code
        } else {
            credentials::CREDENTIAL_UNAVAILABLE
        }
    })?;
    let collector = unit
        .collector
        .as_ref()
        .ok_or("external_source_unavailable")?;
    let observation = collector::run(collector, &context, home)
        .await
        .map_err(|code| {
            if unit.auth_family != "anthropic" || source != "claude-oauth-usage" {
                return "external_probe_failed";
            }
            match code.as_str() {
                "collector_exit_status:90" => "claude_usage_transport_failed",
                "collector_exit_status:91" => "claude_usage_auth_rejected",
                "collector_exit_status:92" => "claude_usage_rate_limited",
                "collector_exit_status:93" => "claude_usage_http_failed",
                "collector_exit_status:94" => "claude_usage_response_invalid",
                _ => "external_probe_failed",
            }
        })?;
    if credentials::output_contains_credential(&observation, &context) {
        return Err("collector_output_contains_credential".into());
    }
    let envelope = json!({
        "version": 1, "config_revision": settings.revision, "account": unit.account,
        "provider": unit.provider, "source": source, "observation": observation,
    });
    // Validate on the credential-owning side too: arbitrary script fields must not cross the pipe.
    verify(&settings, envelope.clone(), now()?)?;
    Ok(envelope)
}

/// Verifies a bounded worker envelope against current broker configuration without reading secrets.
///
/// Revision, account, provider, source and execution owner must all agree. Model membership and
/// physical-account identity come from the broker; worker-supplied scope fields are rejected.
/// This function performs no persistence and does not establish replay/idempotency semantics.
pub(crate) fn verify(settings: &Settings, envelope: Value, now: f64) -> Result<Verified, String> {
    // Reserve one byte for the newline emitted by the probe CLI.
    serde_json::to_writer(ByteBudget(MAX_ENVELOPE_BYTES - 1), &envelope)
        .map_err(|_| "external_envelope_too_large")?;
    let envelope: Envelope =
        serde_json::from_value(envelope).map_err(|_| "external_envelope_invalid")?;
    if envelope.version != 1 {
        return Err("external_envelope_version".into());
    }
    if envelope.config_revision != settings.revision {
        return Err("external_revision_mismatch".into());
    }
    let unit = binding(
        settings,
        &envelope.account,
        &envelope.provider,
        &envelope.source,
    )?;
    let scope = CollectorScope {
        runtime: unit.provider.clone(),
        source: unit.source().ok_or("external_source_unavailable")?,
        models: unit.model_ids(),
    };
    let source = scope.source.clone();
    let snapshot = normalize_collector_output(
        &unit.account,
        &scope,
        &envelope.observation,
        now,
        MAX_OUTPUT_WINDOWS,
        MAX_OUTPUT_MODELS,
    )
    .map_err(|_| "collector_output_invalid")?;
    if snapshot.models.is_empty() {
        return Err("collector_output_empty".into());
    }
    Ok(Verified {
        runtime: unit.provider.clone(),
        source,
        snapshot,
    })
}

/// Fixed probe failure codes that may be reported and stored; the launcher script allows
/// exactly the same codes. Anything else is never retained, so no free-form diagnostic or
/// secret can reach the service through this path.
pub(crate) const PROBE_FAILURE_CODES: &[&str] = &[
    credentials::CREDENTIAL_UNAVAILABLE,
    credentials::CREDENTIAL_EXPIRED,
    credentials::CREDENTIAL_LOGGED_OUT,
    credentials::CREDENTIAL_REFRESH_FAILED,
    credentials::CREDENTIAL_REFRESH_LIMITED,
    credentials::CREDENTIAL_REFRESH_UNSUPPORTED_HOST,
    credentials::CREDENTIAL_REFRESH_POLICY_CACHE_UNKNOWN,
    credentials::CREDENTIAL_REFRESH_CLEANUP_UNCONFIRMED,
    "claude_usage_transport_failed",
    "claude_usage_auth_rejected",
    "claude_usage_rate_limited",
    "claude_usage_http_failed",
    "claude_usage_response_invalid",
    "external_probe_failed",
    "external_config_invalid",
    "external_source_unavailable",
    "collector_output_invalid",
    "collector_output_empty",
    "collector_output_contains_credential",
];

/// Strict worker report of a failed probe; it carries no observation and no revision.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FailureEnvelope {
    version: u8,
    account: String,
    provider: String,
    source: String,
    failure: FailureCode,
}

/// The only field a failure report may carry.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FailureCode {
    code: String,
}

/// A failed probe checked against the broker's current configuration.
pub(crate) struct VerifiedFailure {
    /// Account that owns the failing source.
    pub account: crate::quota::AccountId,
    /// Stable source identity from the broker's configuration.
    pub source: String,
    /// Allowlisted failure code.
    pub code: String,
}

/// Builds the version-1 failure report the credential-owner launcher submits.
pub(crate) fn failure_envelope(account: &str, provider: &str, source: &str, code: &str) -> Value {
    json!({"version":1,"account":account,"provider":provider,"source":source,"failure":{"code":code}})
}

/// Verifies a failure report: exact configured external binding and an allowlisted code.
pub(crate) fn verify_failure(
    settings: &Settings,
    envelope: Value,
) -> Result<VerifiedFailure, String> {
    serde_json::to_writer(ByteBudget(MAX_ENVELOPE_BYTES - 1), &envelope)
        .map_err(|_| "external_envelope_too_large")?;
    let envelope: FailureEnvelope =
        serde_json::from_value(envelope).map_err(|_| "external_envelope_invalid")?;
    if envelope.version != 1 {
        return Err("external_envelope_version".into());
    }
    if !PROBE_FAILURE_CODES.contains(&envelope.failure.code.as_str()) {
        return Err("external_failure_code_invalid".into());
    }
    let unit = binding(
        settings,
        &envelope.account,
        &envelope.provider,
        &envelope.source,
    )?;
    Ok(VerifiedFailure {
        source: unit.source().ok_or("external_source_unavailable")?,
        account: unit.account.clone(),
        code: envelope.failure.code,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::config::QuotaConfig;
    use std::os::unix::fs::PermissionsExt;

    /// Plans synthetic settings with the revision used by the fixture envelope.
    fn planned(config: QuotaConfig) -> Settings {
        Settings {
            sources: config.plan().unwrap(),
            config,
            revision: "revision-one".into(),
        }
    }

    /// Defines a synthetic external source that never resolves host credentials.
    fn fixture() -> &'static str {
        r#"
[[sources]]
account = "account-one"
provider = "openai"
auth_family = "openai"
credential = "native:codex"
native_directory = "/synthetic/codex"
execution = "external"
models = [{ id = "alias", native_model = "native-lane" }]
[sources.harness]
id = "codex"
binary = "/synthetic/bin/codex"
[sources.collector]
command = "/synthetic/bin/quota"
source = "provider-quota"
"#
    }

    /// Returns an in-scope observation whose time is controlled by the test.
    fn observation() -> Value {
        json!({"version":1,"windows":[{"pool":"shared","window":"hour","models":["native-lane"],"remaining_percent":42,"observed_at":100}]})
    }

    /// Wraps a synthetic observation with an exact configured binding and revision.
    fn envelope() -> Value {
        json!({"version":1,"config_revision":"revision-one","account":"account-one","provider":"openai","source":"provider-quota","observation":observation()})
    }

    #[test]
    fn verification_uses_broker_scope_and_unions_only_configured_aliases() {
        let mut config = QuotaConfig::parse(fixture()).unwrap();
        let mut alias = config.sources[0].clone();
        alias.provider = "other-alias".into();
        alias.models[0].native_model = Some("second-lane".into());
        config.sources.push(alias);
        let mut raw = envelope();
        raw["observation"]["windows"][0]["models"] = json!(["native-lane", "second-lane"]);
        let verified = verify(&planned(config), raw, 100.0).unwrap();
        assert_eq!(verified.runtime, "openai");
        assert_eq!(verified.snapshot.account.as_str(), "account-one");
        assert_eq!(verified.snapshot.models.len(), 2);
        for model in verified.snapshot.models {
            assert_eq!(model.pools[0].windows[0].source, "provider-quota");
            assert!(model.pools[0].key.belongs_to(&verified.snapshot.account));
        }
    }

    #[test]
    fn revision_binding_and_execution_are_fenced() {
        let mut config = QuotaConfig::parse(fixture()).unwrap();
        let settings = planned(config.clone());
        for field in ["config_revision", "account", "provider", "source"] {
            let mut raw = envelope();
            raw[field] = json!("SYNTHETIC_UNTRUSTED_INPUT");
            let error = verify(&settings, raw, 100.0).err().unwrap();
            assert!(!error.contains("SYNTHETIC_UNTRUSTED_INPUT"));
        }
        config.sources[0].execution = ExecutionMode::Service;
        assert_eq!(
            verify(&planned(config), envelope(), 100.0).err().unwrap(),
            "external_source_unavailable"
        );
    }

    #[test]
    fn rejects_malformed_untrusted_empty_and_oversized_envelopes() {
        let settings = planned(QuotaConfig::parse(fixture()).unwrap());
        let mut invalid = vec![Value::Null];
        for version in [json!(0), json!(2), json!(1.5), json!("1")] {
            let mut raw = envelope();
            raw["version"] = version;
            invalid.push(raw);
        }
        let mut raw = envelope();
        raw.as_object_mut().unwrap().remove("account");
        invalid.push(raw);
        let mut raw = envelope();
        raw["scope"] = json!({"models":["foreign"]});
        invalid.push(raw);
        let mut raw = envelope();
        raw["observation"]["windows"][0]["models"] = json!(["foreign"]);
        invalid.push(raw);
        let mut raw = envelope();
        raw["observation"]["account"] = json!("foreign");
        invalid.push(raw);
        let mut raw = envelope();
        raw["observation"]["windows"][0]["source"] = json!("foreign");
        invalid.push(raw);
        let mut raw = envelope();
        raw["observation"]["windows"][0]["observed_at"] = json!(101);
        invalid.push(raw);
        let mut raw = envelope();
        raw["observation"]["windows"] = json!([]);
        invalid.push(raw);
        let mut raw = envelope();
        raw["observation"]["windows"] = json!(vec![
            observation()["windows"][0].clone();
            MAX_OUTPUT_WINDOWS + 1
        ]);
        invalid.push(raw);
        for raw in invalid {
            assert!(verify(&settings, raw, 100.0).is_err());
        }
        let mut raw = envelope();
        raw["observation"] = json!("x".repeat(MAX_ENVELOPE_BYTES));
        assert_eq!(
            verify(&settings, raw, 100.0).err().unwrap(),
            "external_envelope_too_large"
        );
        assert!(verify(&settings, envelope(), f64::NAN).is_err());
    }

    /// Creates private synthetic inputs and a small shell collector, using no real login or env token.
    fn probe_fixture(directory: &Path, output: &Value, exit: u8) -> std::path::PathBuf {
        let token = directory.join("token");
        std::fs::write(&token, "SYNTHETIC_PROBE_SECRET").unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        let script = directory.join("probe.sh");
        std::fs::write(&script, format!("#!/bin/sh\n/bin/cat >/dev/null\nprintf '%s' '{}'\nprintf '%s' 'SYNTHETIC_STDERR_SECRET' >&2\nexit {exit}\n", output.to_string().replace('\'', "'\\''"))).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let config = fixture()
            .replace(
                "credential = \"native:codex\"",
                &format!("credential = \"file:{}\"", token.display()),
            )
            .replace("native_directory = \"/synthetic/codex\"", "")
            .replace("/synthetic/bin/quota", script.to_str().unwrap());
        let path = directory.join("config.toml");
        std::fs::write(&path, config).unwrap();
        path
    }

    #[tokio::test]
    async fn probe_returns_only_a_fenced_observation_and_never_private_context() {
        let directory = tempfile::tempdir().unwrap();
        let path = probe_fixture(directory.path(), &observation(), 0);
        let raw = probe(
            &path,
            directory.path(),
            "account-one",
            "openai",
            "provider-quota",
        )
        .await
        .unwrap();
        let settings = Settings::load(&path).unwrap();
        assert_eq!(raw["config_revision"], settings.revision);
        assert_eq!(raw["observation"], observation());
        assert!(!raw.to_string().contains("SECRET"));
        assert!(verify(&settings, raw, 100.0).is_ok());
        let error = probe(
            &path,
            directory.path(),
            "foreign",
            "openai",
            "provider-quota",
        )
        .await
        .unwrap_err();
        assert_eq!(error, "external_source_unavailable");
    }

    #[tokio::test]
    async fn expired_claude_login_is_reported_before_the_collector_runs() {
        let directory = tempfile::tempdir().unwrap();
        let login = directory.path().join("claude-config");
        std::fs::create_dir(&login).unwrap();
        let store = login.join(".credentials.json");
        std::fs::write(
            &store,
            r#"{"claudeAiOauth":{"accessToken":"SYNTHETIC_PROBE_SECRET","expiresAt":1000}}"#,
        )
        .unwrap();
        std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o600)).unwrap();
        let marker = directory.path().join("collector-ran");
        let script = directory.path().join("probe.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\n: > '{}'\nexit 1\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let config = fixture()
            .replace("provider = \"openai\"", "provider = \"claude\"")
            .replace("auth_family = \"openai\"", "auth_family = \"anthropic\"")
            .replace("\"native:codex\"", "\"native:claude-code\"")
            .replace("/synthetic/codex", login.to_str().unwrap())
            .replace("id = \"codex\"", "id = \"claude-code\"")
            .replace("/synthetic/bin/quota", script.to_str().unwrap());
        let path = directory.path().join("config.toml");
        std::fs::write(&path, config).unwrap();
        let error = probe(
            &path,
            directory.path(),
            "account-one",
            "claude",
            "provider-quota",
        )
        .await
        .unwrap_err();
        assert_eq!(error, credentials::CREDENTIAL_EXPIRED);
        assert!(!marker.exists());
    }

    /// Probes a synthetic Claude login whose private credential file holds `document`,
    /// returning the probe error and whether the collector script ran.
    async fn claude_probe(document: &str) -> (Option<String>, bool) {
        let directory = tempfile::tempdir().unwrap();
        let login = directory.path().join("claude-config");
        std::fs::create_dir(&login).unwrap();
        let store = login.join(".credentials.json");
        std::fs::write(&store, document).unwrap();
        std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o600)).unwrap();
        let marker = directory.path().join("collector-ran");
        let script = directory.path().join("probe.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\n: > '{}'\nexit 1\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let config = fixture()
            .replace("provider = \"openai\"", "provider = \"claude\"")
            .replace("auth_family = \"openai\"", "auth_family = \"anthropic\"")
            .replace("\"native:codex\"", "\"native:claude-code\"")
            .replace("/synthetic/codex", login.to_str().unwrap())
            .replace("id = \"codex\"", "id = \"claude-code\"")
            .replace("/synthetic/bin/quota", script.to_str().unwrap());
        let path = directory.path().join("config.toml");
        std::fs::write(&path, config).unwrap();
        let error = probe(
            &path,
            directory.path(),
            "account-one",
            "claude",
            "provider-quota",
        )
        .await
        .err();
        (error, marker.exists())
    }

    /// An ended Claude login is its own failure code, found before any collector runs and
    /// without echoing a single credential field; other credential problems keep their codes.
    #[tokio::test]
    async fn ended_claude_login_is_reported_as_logged_out_without_secrets() {
        let far = 4_102_444_800_000_i64;
        let logged_out = [
            // The incident's file: both tokens emptied and the login ended by time limit.
            r#"{"claudeAiOauth":{"accessToken":"","refreshToken":"","expiresAt":1000,"refreshTokenExpiresAt":2000,"loginEnded":"time_limit","subscriptionType":"max"}}"#.to_owned(),
            // The same facts at the document root.
            r#"{"accessToken":"","refreshToken":"","loginEnded":"time_limit"}"#.to_owned(),
            // Empty tokens without an explicit marker.
            r#"{"claudeAiOauth":{"accessToken":"","refreshToken":""}}"#.to_owned(),
            // Valid-looking fake tokens are refused once the login has ended.
            format!(r#"{{"claudeAiOauth":{{"accessToken":"SYNTHETIC_ACCESS_SECRET","refreshToken":"SYNTHETIC_REFRESH_SECRET","expiresAt":{far},"loginEnded":"time_limit"}}}}"#),
            // Expired access token and refresh token: nothing can renew it.
            r#"{"claudeAiOauth":{"accessToken":"SYNTHETIC_ACCESS_SECRET","refreshToken":"SYNTHETIC_REFRESH_SECRET","expiresAt":1000,"refreshTokenExpiresAt":2000}}"#.to_owned(),
            // An emptied access token with an expired refresh token.
            r#"{"claudeAiOauth":{"accessToken":"","refreshToken":"SYNTHETIC_REFRESH_SECRET","refreshTokenExpiresAt":2000}}"#.to_owned(),
        ];
        for document in &logged_out {
            let (error, ran) = claude_probe(document).await;
            assert_eq!(
                error.as_deref(),
                Some(credentials::CREDENTIAL_LOGGED_OUT),
                "{document}"
            );
            assert!(!ran);
        }
        // Expired access token that Claude Code can still renew stays `credential_expired`.
        let renewable = format!(
            r#"{{"claudeAiOauth":{{"accessToken":"SYNTHETIC_ACCESS_SECRET","refreshToken":"SYNTHETIC_REFRESH_SECRET","expiresAt":1000,"refreshTokenExpiresAt":{far}}}}}"#
        );
        let (error, ran) = claude_probe(&renewable).await;
        assert_eq!(error.as_deref(), Some(credentials::CREDENTIAL_EXPIRED));
        assert!(!ran);
        // Unreadable, foreign and empty documents are not mistaken for a logout.
        for document in [
            "not json",
            "{}",
            r#"{"claudeAiOauth":{}}"#,
            r#"{"other":true}"#,
        ] {
            let (error, ran) = claude_probe(document).await;
            assert_eq!(
                error.as_deref(),
                Some(credentials::CREDENTIAL_UNAVAILABLE),
                "{document}"
            );
            assert!(!ran);
        }
        // A valid-looking login with a future expiry reaches the collector.
        let valid = format!(
            r#"{{"claudeAiOauth":{{"accessToken":"SYNTHETIC_ACCESS_SECRET","refreshToken":"SYNTHETIC_REFRESH_SECRET","expiresAt":{far},"refreshTokenExpiresAt":{far},"subscriptionType":"max"}}}}"#
        );
        let (error, ran) = claude_probe(&valid).await;
        assert_eq!(error.as_deref(), Some("external_probe_failed"));
        assert!(ran);
    }

    /// A failure report is verified against the configuration and carries only an
    /// allowlisted code; any other shape or text is refused.
    #[test]
    fn failure_reports_are_strict_and_allowlisted() {
        let settings = planned(QuotaConfig::parse(fixture()).unwrap());
        let report = |code: &str| failure_envelope("account-one", "openai", "provider-quota", code);
        for code in PROBE_FAILURE_CODES {
            let verified = verify_failure(&settings, report(code)).unwrap();
            assert_eq!(verified.code, *code);
            assert_eq!(verified.source, "provider-quota");
            assert_eq!(verified.account.as_str(), "account-one");
        }
        for code in [
            "SYNTHETIC_SECRET_CANARY",
            "",
            "credential_logged_out\nx",
            "unknown",
        ] {
            let error = verify_failure(&settings, report(code)).err().unwrap();
            assert!(!error.contains("SYNTHETIC_SECRET_CANARY"));
        }
        for field in ["account", "provider", "source"] {
            let mut raw = report("credential_logged_out");
            raw[field] = json!("SYNTHETIC_UNTRUSTED_INPUT");
            let error = verify_failure(&settings, raw).err().unwrap();
            assert!(!error.contains("SYNTHETIC_UNTRUSTED_INPUT"));
        }
        let mut extra = report("credential_logged_out");
        extra["failure"]["detail"] = json!("SYNTHETIC_SECRET_CANARY");
        assert!(verify_failure(&settings, extra).is_err());
        let mut extra = report("credential_logged_out");
        extra["observation"] = observation();
        assert!(verify_failure(&settings, extra).is_err());
        let mut version = report("credential_logged_out");
        version["version"] = json!(2);
        assert_eq!(
            verify_failure(&settings, version).err().unwrap(),
            "external_envelope_version"
        );
        let mut internal = QuotaConfig::parse(fixture()).unwrap();
        internal.sources[0].execution = ExecutionMode::Service;
        assert!(verify_failure(&planned(internal), report("credential_logged_out")).is_err());
    }

    #[tokio::test]
    async fn probe_rejects_credential_echo_invalid_output_and_script_failure() {
        for (output, exit, expected) in [
            (
                json!({"echo":"SYNTHETIC_PROBE_SECRET"}),
                0,
                "collector_output_contains_credential",
            ),
            (
                json!({"raw":"SYNTHETIC_UNTRUSTED_INPUT"}),
                0,
                "collector_output_invalid",
            ),
            (observation(), 7, "external_probe_failed"),
            (observation(), 92, "external_probe_failed"),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = probe_fixture(directory.path(), &output, exit);
            assert_eq!(
                probe(
                    &path,
                    directory.path(),
                    "account-one",
                    "openai",
                    "provider-quota"
                )
                .await
                .unwrap_err(),
                expected
            );
        }
    }

    /// Only reserved Claude usage collector exits become fixed Claude usage diagnostics.
    #[tokio::test]
    async fn probe_reports_safe_claude_usage_errors() {
        for (exit, expected) in [
            (90, "claude_usage_transport_failed"),
            (91, "claude_usage_auth_rejected"),
            (92, "claude_usage_rate_limited"),
            (93, "claude_usage_http_failed"),
            (94, "claude_usage_response_invalid"),
            (95, "external_probe_failed"),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = probe_fixture(directory.path(), &observation(), exit);
            let contents = std::fs::read_to_string(&path)
                .unwrap()
                .replace("auth_family = \"openai\"", "auth_family = \"anthropic\"")
                .replace("provider-quota", "claude-oauth-usage");
            std::fs::write(&path, contents).unwrap();
            assert_eq!(
                probe(
                    &path,
                    directory.path(),
                    "account-one",
                    "openai",
                    "claude-oauth-usage"
                )
                .await
                .unwrap_err(),
                expected
            );
        }
    }
}
