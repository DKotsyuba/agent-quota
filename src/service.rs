//! Quota collection and read-only projections over the independent local store.
use crate::{
    advice,
    backoff::AccountBackoff,
    collector,
    config::{ExecutionMode, LimitsSource, QuotaConfig, Settings, SourceConfig},
    credentials, delegated,
    forecast::{self, Forecast, Key, RateEvidence, Sample, WindowExplanation},
    label, pace,
    pace_view::{self, BindingView, PaceAccountView, PaceWindowView, ProbeFailureView},
    plan, priority,
    quota::{
        AccountId, CollectorScope, MAX_OUTPUT_MODELS, MAX_OUTPUT_WINDOWS,
        normalize_collector_output,
    },
    redeem, refresh,
    setting::{self, AccountSetting},
    store::{
        AccountQuotaHistory, ExhaustionLatch, PriorityError, QuotaStore, RedeemError, StoreError,
        StoredWindow,
    },
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{DirBuilder, File, OpenOptions},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    str::FromStr,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::watch;

/// Limits expansion of account/model views; oversized scopes fail explicitly.
const MAX_VIEW_MODELS: usize = 4096;
/// Bounds the total physical windows and latches returned by one request.
const MAX_VIEW_WINDOWS: usize = 4096;
/// Bounds per-request window and model comparisons before constructing a response.
const MAX_VIEW_COMPARISONS: usize = 250_000;

/// Safe, nonsecret status of one configured collector round.
#[derive(Clone, Serialize)]
struct SourceReport {
    account: String,
    provider: String,
    source: String,
    status: &'static str,
    windows: usize,
    issues: Vec<String>,
}

/// The latest collection attempt; absence means no round has completed yet.
#[derive(Clone, Serialize)]
struct RoundReport {
    observed_at: f64,
    ok: bool,
    error: Option<String>,
    config_revision: Option<String>,
    sources: Vec<SourceReport>,
}

/// Last accepted owner-run external observation for one account and source.
#[derive(Clone, Serialize)]
struct ExternalReport {
    account: String,
    provider: String,
    source: String,
    config_revision: String,
    accepted_at: f64,
    revision: i64,
}

/// Owned service state. Publish a new collection plan under settings then store lock order.
pub(crate) struct Engine {
    home: PathBuf,
    _home_lock: File,
    config_path: PathBuf,
    settings: Mutex<Arc<Settings>>,
    store: Mutex<QuotaStore>,
    backoff: Mutex<AccountBackoff>,
    last_round: Mutex<Option<RoundReport>>,
    external_reports: Mutex<BTreeMap<(String, String), ExternalReport>>,
    started_at: f64,
    source_epoch: String,
}

/// Returns Unix seconds; a pre-epoch clock is represented by zero, as in agent-run.
fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

/// Creates or validates an owner-private service home without changing existing permissions.
pub(crate) fn prepare_home(home: &Path) -> Result<PathBuf, String> {
    if !home.is_absolute() {
        return Err("home_must_be_absolute".into());
    }
    match DirBuilder::new().mode(0o700).create(home) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err("home_unavailable".into()),
    }
    let metadata = std::fs::symlink_metadata(home).map_err(|_| "home_unavailable")?;
    // SAFETY: geteuid has no pointer arguments or side effects.
    let uid = unsafe { libc::geteuid() };
    if !metadata.file_type().is_dir() || metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
        return Err("home_not_private".into());
    }
    std::fs::canonicalize(home).map_err(|_| "home_unavailable".into())
}

/// Holds an owner-private lock so two services cannot share one database and schedule.
fn lock_home(home: &Path) -> Result<File, String> {
    let path = home.join("quota.lock");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .map_err(|_| "unsafe_home_lock")?;
    let opened = file.metadata().map_err(|_| "unsafe_home_lock")?;
    let named = std::fs::symlink_metadata(&path).map_err(|_| "unsafe_home_lock")?;
    // SAFETY: geteuid has no pointer arguments or side effects.
    let uid = unsafe { libc::geteuid() };
    if !opened.is_file()
        || opened.uid() != uid
        || opened.mode() & 0o077 != 0
        || opened.nlink() != 1
        || opened.dev() != named.dev()
        || opened.ino() != named.ino()
    {
        return Err("unsafe_home_lock".into());
    }
    fs2::FileExt::try_lock_exclusive(&file).map_err(|_| "home_already_owned".to_owned())?;
    Ok(file)
}

/// Ensures scheduled accounts exist before their configuration becomes visible.
fn register_accounts<'a>(
    store: &mut QuotaStore,
    accounts: impl IntoIterator<Item = &'a AccountId>,
) -> Result<(), &'static str> {
    for account in accounts {
        store
            .register_account(account)
            .map_err(|_| "storage_error")?;
    }
    Ok(())
}

impl Engine {
    /// Opens one private quota home and validates configuration before starting work.
    pub(crate) fn open(home: &Path, config_path: &Path) -> Result<Arc<Self>, String> {
        if !config_path.is_absolute() {
            return Err("config_path_must_be_absolute".into());
        }
        let home = prepare_home(home)?;
        let home_lock = lock_home(&home)?;
        let settings = Settings::load(config_path)?;
        let mut store =
            QuotaStore::open(&home.join("quota.sqlite")).map_err(|_| "storage_error".to_owned())?;
        register_accounts(&mut store, settings.scheduled_accounts())?;
        let source_epoch = store.epoch().map_err(|_| "storage_error")?;
        let backoff = AccountBackoff::load(&home).map_err(|_| "backoff_unavailable")?;
        Ok(Arc::new(Self {
            home,
            _home_lock: home_lock,
            config_path: config_path.to_path_buf(),
            settings: Mutex::new(Arc::new(settings)),
            store: Mutex::new(store),
            backoff: Mutex::new(backoff),
            last_round: Mutex::new(None),
            external_reports: Mutex::new(BTreeMap::new()),
            started_at: now(),
            source_epoch,
        }))
    }

    /// Reuses the accepted plan for unchanged bytes and publishes a new plan only after validation.
    fn reload(&self) -> Result<Arc<Settings>, String> {
        // Serialize the file observation with publication so competing reloads cannot publish out of order.
        let mut current = self.settings.lock().map_err(|_| "internal_error")?;
        let (bytes, revision) = Settings::read_versioned(&self.config_path)?;
        if revision != current.revision {
            let next = Settings::parse(&bytes, revision)?;
            let previous_accounts = current.scheduled_accounts();
            let next_accounts = next.scheduled_accounts();
            let mut added = next_accounts
                .difference(&previous_accounts)
                .copied()
                .peekable();
            if added.peek().is_some() {
                let mut store = self.store.lock().map_err(|_| "internal_error")?;
                register_accounts(&mut store, added)?;
            }
            *current = Arc::new(next);
        }
        Ok(Arc::clone(&current))
    }

    /// Returns the latest nonsecret service and collection status.
    pub(crate) fn status(&self) -> Result<Value, &'static str> {
        let source_count = self
            .settings
            .lock()
            .map_err(|_| "internal_error")?
            .sources
            .len();
        let last_round = self
            .last_round
            .lock()
            .map_err(|_| "internal_error")?
            .clone();
        let external: Vec<ExternalReport> = self
            .external_reports
            .lock()
            .map_err(|_| "internal_error")?
            .values()
            .cloned()
            .collect();
        let settings = self.settings.lock().map_err(|_| "internal_error")?.clone();
        // Only configured sources are listed; each carries its configured `login_hint`.
        let probe_failures: Vec<Value> = self
            .store
            .lock()
            .map_err(|_| "internal_error")?
            .probe_failures()
            .map_err(|_| "storage_error")?
            .into_iter()
            .filter_map(|failure| {
                let source = settings.sources.iter().find(|source| {
                    source.account.as_str() == failure.account
                        && source.source().as_deref() == Some(failure.source.as_str())
                })?;
                let mut entry = json!({
                    "account": failure.account, "provider": source.provider,
                    "source": failure.source, "code": failure.code,
                    "since": failure.since, "updated_at": failure.updated_at,
                });
                if let Some(hint) = &source.login_hint {
                    entry["login_hint"] = json!(hint);
                }
                Some(entry)
            })
            .collect();
        Ok(
            json!({"product":"agent-quota", "version":env!("CARGO_PKG_VERSION"), "status":"running", "started_at":self.started_at,
            "source_count":source_count, "last_collection":last_round, "external_collection":external,
            "probe_failures":probe_failures}),
        )
    }

    /// Returns bounded samples of configured filter candidates without reading quota history.
    fn scope_options(&self) -> Result<Value, &'static str> {
        let settings = self.settings.lock().map_err(|_| "internal_error")?;
        let sources = &settings.config.sources;
        let accounts: BTreeSet<_> = sources
            .iter()
            .map(|source| source.account.as_str())
            .collect();
        let models: BTreeSet<_> = sources
            .iter()
            .flat_map(|source| source.models.iter().map(|model| model.id.as_str()))
            .collect();
        Ok(json!({
            "accounts": accounts.iter().take(crate::ipc::SCOPE_SAMPLE_SIZE).collect::<Vec<_>>(),
            "models": models.iter().take(crate::ipc::SCOPE_SAMPLE_SIZE).collect::<Vec<_>>(),
            "more_accounts": accounts.len() > crate::ipc::SCOPE_SAMPLE_SIZE,
            "more_models": models.len() > crate::ipc::SCOPE_SAMPLE_SIZE,
        }))
    }

    /// Runs one sequential collection round and retains only bounded safe diagnostics.
    pub(crate) async fn collect_round(&self) -> Result<(), String> {
        let started = now();
        let settings = match self.reload() {
            Ok(settings) => settings,
            Err(error) => {
                let mut last = self.last_round.lock().map_err(|_| "internal_error")?;
                *last = Some(RoundReport {
                    observed_at: started,
                    ok: false,
                    error: Some(error.clone()),
                    config_revision: None,
                    sources: Vec::new(),
                });
                return Err(error);
            }
        };
        let mut results = Vec::with_capacity(settings.sources.len());
        let mut all_ok = true;
        for source in &settings.sources {
            let at = now();
            let source_id = source.source().ok_or("collector_config_invalid")?;
            let binding = source
                .collector
                .as_ref()
                .ok_or("collector_config_invalid")?;
            if source.execution == ExecutionMode::External {
                results.push(SourceReport {
                    account: source.account.as_str().to_owned(),
                    provider: source.provider.clone(),
                    source: source_id,
                    status: "external",
                    windows: 0,
                    issues: Vec::new(),
                });
                continue;
            }
            let mut issues = Vec::new();
            let mut windows = 0;
            let suppressed = {
                let backoff = self.backoff.lock().map_err(|_| "internal_error")?;
                backoff.suppressed(&source.account, &source_id, at)
            };
            if source.models.is_empty() {
                issues.push("no_bound_models".to_owned());
            } else if suppressed {
                let guard = self.backoff.lock().map_err(|_| "internal_error")?;
                issues.push("backoff".to_owned());
                if let Some(issue) = guard.last_failure(&source.account, &source_id) {
                    issues.push(format!("last_failure:{issue}"));
                }
            } else {
                let outcome = async {
                    refresh::renew_if_due(source, &self.home, at)
                        .await
                        .map_err(str::to_owned)?;
                    let context = source.context(now()).map_err(str::to_owned)?;
                    let raw = collector::run(binding, &context, &self.home).await?;
                    if credentials::output_contains_credential(&raw, &context) {
                        return Err("collector_output_contains_credential".to_owned());
                    }
                    let scope = CollectorScope {
                        runtime: source.provider.clone(),
                        source: source_id.clone(),
                        models: source.model_ids(),
                    };
                    let snapshot = normalize_collector_output(
                        &source.account,
                        &scope,
                        &raw,
                        now(),
                        MAX_OUTPUT_WINDOWS,
                        MAX_OUTPUT_MODELS,
                    )
                    .map_err(|_| "collector_output_invalid".to_owned())?;
                    let count = snapshot
                        .models
                        .iter()
                        .flat_map(|model| &model.pools)
                        .flat_map(|pool| {
                            pool.windows
                                .iter()
                                .map(|window| (pool.key.as_str(), window.name.as_str()))
                        })
                        .collect::<BTreeSet<_>>()
                        .len();
                    self.store
                        .lock()
                        .map_err(|_| "internal_error")?
                        .record_snapshot(
                            &scope.runtime,
                            &snapshot,
                            settings.config.sample_retention,
                            now(),
                        )
                        .map_err(|_| "store_failed".to_owned())?;
                    Ok::<usize, String>(count)
                }
                .await;
                let mut backoff = self.backoff.lock().map_err(|_| "internal_error")?;
                match outcome {
                    Ok(count) => {
                        windows = count;
                        backoff.record_success(&source.account, &source_id);
                        if let Ok(mut store) = self.store.lock() {
                            let _ = store.clear_probe_failure(&source.account, &source_id);
                        }
                    }
                    Err(code) => {
                        backoff.record_failure(&source.account, &source_id, at, code.clone());
                        if delegated::PROBE_FAILURE_CODES.contains(&code.as_str())
                            && let Ok(mut store) = self.store.lock()
                        {
                            let _ =
                                store.record_probe_failure(&source.account, &source_id, &code, at);
                        }
                        issues.push(code);
                    }
                }
            }
            let status = if issues.is_empty() {
                if windows == 0 { "no_data" } else { "collected" }
            } else {
                "failed"
            };
            all_ok &= status != "failed";
            results.push(SourceReport {
                account: source.account.as_str().to_owned(),
                provider: source.provider.clone(),
                source: source_id,
                status,
                windows,
                issues,
            });
        }
        let save_failed = self
            .backoff
            .lock()
            .map_err(|_| "internal_error")?
            .save(&self.home, now())
            .is_err();
        let report = RoundReport {
            observed_at: started,
            ok: all_ok && !save_failed,
            error: save_failed.then(|| "backoff_persist_failed".to_owned()),
            config_revision: Some(settings.revision.clone()),
            sources: results,
        };
        *self.last_round.lock().map_err(|_| "internal_error")? = Some(report);
        Ok(())
    }

    /// Validates and commits one credential-owner probe without resolving its secrets.
    pub(crate) fn ingest(&self, envelope: Value) -> Result<Value, &'static str> {
        if envelope.get("failure").is_some() {
            return self.ingest_failure(envelope);
        }
        let settings = self.settings.lock().map_err(|_| "internal_error")?;
        self.check_config_revision(&settings.revision)?;
        let verified =
            delegated::verify(&settings, envelope, now()).map_err(|_| "invalid_observation")?;
        let mut store = self.store.lock().map_err(|_| "internal_error")?;
        let mut reports = self.external_reports.lock().map_err(|_| "internal_error")?;
        self.check_config_revision(&settings.revision)?;
        let at = now();
        let committed = store
            .record_snapshot(
                &verified.runtime,
                &verified.snapshot,
                settings.config.sample_retention,
                at,
            )
            .map_err(|_| "outcome_unknown")?;
        let account = verified.snapshot.account.as_str().to_owned();
        let report = ExternalReport {
            account: account.clone(),
            provider: verified.runtime,
            source: verified.source.clone(),
            config_revision: settings.revision.clone(),
            accepted_at: at,
            revision: committed,
        };
        // A collected observation ends any earlier failure of this source. Its own
        // revision advance matters only when a failure row existed.
        let revision = match store.clear_probe_failure(&verified.snapshot.account, &verified.source)
        {
            Ok(true) => committed.saturating_add(1),
            _ => committed,
        };
        reports.insert((account, verified.source), report);
        Ok(json!({"stored":true,"revision":revision}))
    }

    /// Fences ingestion against an edit to the exact bytes behind the accepted settings.
    fn check_config_revision(&self, accepted_revision: &str) -> Result<(), &'static str> {
        let (_, revision) =
            Settings::read_versioned(&self.config_path).map_err(|_| "config_changed")?;
        if revision != accepted_revision {
            return Err("config_changed");
        }
        Ok(())
    }

    /// Stores the allowlisted failure code of a probe that the credential owner could not
    /// complete. The report is checked against the current configuration but carries no
    /// observation, so it never changes quota facts.
    fn ingest_failure(&self, envelope: Value) -> Result<Value, &'static str> {
        let settings = self.current_settings()?;
        let failure =
            delegated::verify_failure(&settings, envelope).map_err(|_| "invalid_observation")?;
        let mut store = self.store.lock().map_err(|_| "internal_error")?;
        store
            .record_probe_failure(&failure.account, &failure.source, &failure.code, now())
            .map_err(|_| "outcome_unknown")?;
        Ok(json!({"stored":true,"failure":true}))
    }

    /// Returns the current valid configuration, or the last accepted one.
    fn current_settings(&self) -> Result<Arc<Settings>, &'static str> {
        match self.reload() {
            Ok(settings) => Ok(settings),
            Err(_) => Ok(self.settings.lock().map_err(|_| "internal_error")?.clone()),
        }
    }

    /// Removes triggers of accounts without a request waiting for a launcher, so an
    /// expired or aborted request cannot keep starting the path-triggered unit.
    fn sweep_triggers(&self, store: &QuotaStore, sources: &[SourceConfig]) {
        // Without a reliable answer nothing is removed.
        let Ok(known) = store.redeem_instances() else {
            return;
        };
        let waiting: BTreeSet<&str> = known
            .iter()
            .filter(|(_, waits)| *waits)
            .map(|(instance, _)| instance.as_str())
            .collect();
        // Instances recorded on requests cover bindings that were renamed or removed
        // from the configuration after a request was admitted.
        let configured = sources.iter().filter_map(|unit| {
            unit.redeem
                .as_ref()
                .map(|binding| binding.instance(unit.account.as_str()))
        });
        for instance in configured.chain(known.iter().map(|(instance, _)| instance.as_str())) {
            if !waiting.contains(instance) {
                redeem::remove_trigger(&self.home, instance);
            }
        }
    }

    /// Applies the redemption time limits and clears triggers nobody waits for, so an
    /// unreachable launcher cannot be restarted forever by a stale trigger.
    pub(crate) fn redeem_housekeeping(&self) {
        let Ok(sources) = self
            .settings
            .lock()
            .map(|settings| settings.sources.clone())
        else {
            return;
        };
        if let Ok(mut store) = self.store.lock()
            && store.redeem_expire(now()).is_ok()
        {
            self.sweep_triggers(&store, &sources);
        }
    }

    /// Records one idempotent redemption request and triggers its launcher.
    ///
    /// A refusal is a stored `rejected` record, not an error. The provider is not
    /// contacted here; the service holds no credential.
    pub(crate) fn redeem_request(
        &self,
        account: &str,
        credit_id: &str,
        request_id: &str,
    ) -> Result<Value, &'static str> {
        if !redeem::valid_request_id(request_id) || !redeem::valid_credit_id(credit_id) {
            return Err("invalid_request");
        }
        let settings = self.current_settings()?;
        let id = AccountId::from_str(account).map_err(|_| "unknown_account")?;
        if !settings
            .config
            .sources
            .iter()
            .any(|source| source.account == id)
        {
            return Err("unknown_account");
        }
        let binding = redeem::binding(&settings.sources, account);
        let mut store = self.store.lock().map_err(|_| "internal_error")?;
        let at = now();
        let refusal = binding.is_none().then_some("redeem_not_configured");
        // The request is pinned to this exact configuration and launcher instance.
        let pin =
            binding.map(|(_, binding)| (settings.revision.as_str(), binding.instance(account)));
        let mut record = store
            .redeem_request(&id, credit_id, request_id, refusal, pin, at)
            .map_err(redeem_error)?;
        if record.state == "pending"
            && let Some((_, binding)) = binding
            && let Err(code) =
                redeem::write_trigger(&self.home, binding.instance(account), request_id)
        {
            record = store
                .redeem_abort(request_id, code, now())
                .map_err(redeem_error)?;
        }
        self.sweep_triggers(&store, &settings.sources);
        if record.created_at == at as i64 {
            eprintln!(
                "quota redeem: request {} account {} state {}",
                record.request_id, record.account, record.state
            );
        }
        serde_json::to_value(record).map_err(|_| "internal_error")
    }

    /// Returns the latest state of one redemption request.
    pub(crate) fn redeem_status(&self, request_id: &str) -> Result<Value, &'static str> {
        if !redeem::valid_request_id(request_id) {
            return Err("invalid_request");
        }
        let sources = self
            .settings
            .lock()
            .map_err(|_| "internal_error")?
            .sources
            .clone();
        let mut store = self.store.lock().map_err(|_| "internal_error")?;
        let record = store.redeem_status(request_id, now());
        // Reading applies the time limits, which may have ended a waiting request.
        self.sweep_triggers(&store, &sources);
        serde_json::to_value(record.map_err(redeem_error)?).map_err(|_| "internal_error")
    }

    /// Hands an account's pending request to its launcher once and acknowledges the trigger.
    pub(crate) fn redeem_claim(&self, account: &str) -> Result<Value, &'static str> {
        let id = AccountId::from_str(account).map_err(|_| "unknown_account")?;
        let settings = self.current_settings()?;
        let instance = redeem::binding(&settings.sources, account)
            .map_or(account, |(_, binding)| binding.instance(account));
        let mut store = self.store.lock().map_err(|_| "internal_error")?;
        let claim = store
            .redeem_claim(&id, &settings.revision, now())
            .map_err(redeem_error)?;
        // Removed while the store is held, so a new request's trigger cannot be lost.
        redeem::remove_trigger(&self.home, instance);
        self.sweep_triggers(&store, &settings.sources);
        Ok(json!({"request": claim.as_ref().map(redeem::claim_value)}))
    }

    /// Stores the executor's verdict for a claimed request.
    pub(crate) fn redeem_report(&self, outcome: Value) -> Result<Value, &'static str> {
        let outcome = redeem::Outcome::parse(outcome)?;
        let id = AccountId::from_str(&outcome.account).map_err(|_| "unknown_account")?;
        let mut store = self.store.lock().map_err(|_| "internal_error")?;
        let record = store
            .redeem_report(
                &id,
                &outcome.request_id,
                &outcome.claim_token,
                &outcome.state,
                outcome.reason.as_deref(),
                now(),
            )
            .map_err(redeem_error)?;
        eprintln!(
            "quota redeem: request {} account {} state {} reason {}",
            record.request_id,
            record.account,
            record.state,
            record.reason.as_deref().unwrap_or("none")
        );
        serde_json::to_value(record).map_err(|_| "internal_error")
    }

    /// Lists owner priority rules, configured providers and their `until_reset` deadline.
    pub(crate) fn priority_list(&self, peer: Option<u32>) -> Result<Value, &'static str> {
        self.priority_list_at(peer, now())
    }

    /// Builds `priority_list` at one evaluation clock.
    fn priority_list_at(&self, peer: Option<u32>, at: f64) -> Result<Value, &'static str> {
        let settings = self.current_settings()?;
        let resets = self.until_reset(&settings, at);
        let mut providers: Vec<&str> = Vec::new();
        for source in &settings.config.sources {
            if !source.observe_only && !providers.contains(&source.provider.as_str()) {
                providers.push(&source.provider);
            }
        }
        let (revision, rules) = self
            .store
            .lock()
            .map_err(|_| "internal_error")?
            .priority_rules()
            .map_err(priority_error)?;
        let writers = &settings.config.priority.writer_uids;
        let listed = |model_rules: bool| -> Vec<Value> {
            rules
                .iter()
                .filter(|rule| rule.model.is_some() == model_rules)
                .map(|rule| rule.listed(at))
                .collect()
        };
        Ok(json!({
            "priority_revision": revision,
            "evaluated_at": at,
            "writes_enabled": !writers.is_empty(),
            "can_write": peer.is_some_and(|uid| writers.contains(&uid)),
            "providers": providers.iter().map(|provider| json!({
                "provider": provider,
                "until_reset_at": resets.get(*provider),
                "models": configured_models(&settings.config, provider),
            })).collect::<Vec<_>>(),
            "rules": listed(false),
            "model_rules": listed(true),
        }))
    }

    /// Reset of each provider's binding window, from the pace order without owner rules.
    ///
    /// The first model of the provider's order with fresh evidence and a future
    /// binding-window reset decides; a provider without one is absent. A failed
    /// read yields no deadlines.
    fn until_reset(&self, settings: &Settings, at: f64) -> BTreeMap<String, f64> {
        let Ok(collected) = self.collect_locked(settings, &[], None, at) else {
            return BTreeMap::new();
        };
        let paces: Vec<&PaceAccountView> = collected.views.iter().map(|view| &view.pace).collect();
        let order = pace_view::rank(&settings.config, &paces, collected.meta(self, settings, at));
        order
            .providers
            .into_iter()
            .filter_map(|provider| {
                provider
                    .models
                    .iter()
                    .filter(|model| model.pace_state != pace::PaceState::Unknown)
                    .filter_map(|model| model.binding_window.as_ref()?.reset_at)
                    .find(|reset| reset.is_finite() && *reset > at)
                    .map(|reset| (provider.provider, reset))
            })
            .collect()
    }

    /// Applies one authorized `priority_set` or `priority_clear` under compare-and-set.
    pub(crate) fn priority_change(
        &self,
        change: priority::Change,
        peer: Option<u32>,
    ) -> Result<Value, &'static str> {
        self.priority_change_at(change, peer, now())
    }

    /// Applies a priority write at one server clock.
    fn priority_change_at(
        &self,
        change: priority::Change,
        peer: Option<u32>,
        at: f64,
    ) -> Result<Value, &'static str> {
        let settings = self.current_settings()?;
        let writers = &settings.config.priority.writer_uids;
        if writers.is_empty() {
            return Err("priority_writes_disabled");
        }
        let actor = peer
            .filter(|uid| writers.contains(uid))
            .ok_or("unauthorized")?;
        // A provider offered only by observe-only sources is not a priority target.
        let configured = settings
            .config
            .sources
            .iter()
            .any(|source| source.provider == change.provider && !source.observe_only);
        let configured_model = change.model.as_deref().is_some_and(|model| {
            configured_models(&settings.config, &change.provider).contains(&model)
        });
        let unknown_model = change.model.is_some() && !configured_model;
        if let Some(result) = self
            .store
            .lock()
            .map_err(|_| "internal_error")?
            .priority_replay(&change, actor)
            .map_err(priority_error)?
        {
            return Ok(result);
        }
        let expires_at = match change.set.as_ref().map(|set| set.expiry) {
            _ if !configured && change.set.is_some() => return Err("unknown_provider"),
            _ if unknown_model && change.set.is_some() => return Err("unknown_model"),
            None | Some(priority::Expiry::Forever) => None,
            Some(priority::Expiry::Day) => Some(at + priority::DAY_SECONDS),
            Some(priority::Expiry::UntilReset) => Some(
                *self
                    .until_reset(&settings, at)
                    .get(&change.provider)
                    .ok_or("reset_unavailable")?,
            ),
        };
        let mut store = self.store.lock().map_err(|_| "internal_error")?;
        // A clear also removes a rule of a provider or model no longer configured.
        // A provider-level clear looks only at provider rules.
        if !configured || unknown_model {
            let rules = store.priority_rules().map_err(priority_error)?.1;
            let mut stored = rules.iter().filter(|rule| rule.provider == change.provider);
            if !configured
                && !stored
                    .clone()
                    .any(|rule| change.model.is_some() || rule.model.is_none())
            {
                return Err("unknown_provider");
            }
            if unknown_model && !stored.any(|rule| rule.model == change.model) {
                return Err("unknown_model");
            }
        }
        let result = store
            .priority_write(&change, expires_at, actor, at)
            .map_err(priority_error)?;
        if result["status"] == "applied" && result["replayed"] == false {
            eprintln!(
                "quota priority: revision {} provider {}{} {} by uid {actor}",
                result["priority_revision"],
                change.provider,
                change
                    .model
                    .as_ref()
                    .map_or_else(String::new, |model| format!(" model {model}")),
                if change.set.is_some() { "set" } else { "clear" },
            );
        }
        Ok(result)
    }

    /// Reads one page of the priority audit, newest first.
    pub(crate) fn priority_audit(
        &self,
        limit: Option<u32>,
        before: Option<i64>,
    ) -> Result<Value, &'static str> {
        self.priority_audit_at(limit, before, now())
    }

    /// Reads an audit page and marks entries whose new rule has expired by `at`.
    fn priority_audit_at(
        &self,
        limit: Option<u32>,
        before: Option<i64>,
        at: f64,
    ) -> Result<Value, &'static str> {
        let limit = limit.map_or(priority::AUDIT_DEFAULT_LIMIT, |limit| limit as usize);
        if limit == 0 || limit > priority::AUDIT_MAX_LIMIT || before.is_some_and(|id| id < 1) {
            return Err("invalid_request");
        }
        let store = self.store.lock().map_err(|_| "internal_error")?;
        let (revision, _) = store.priority_rules().map_err(priority_error)?;
        let mut entries = store
            .priority_audit(before, limit + 1)
            .map_err(priority_error)?;
        drop(store);
        let more = entries.len() > limit;
        entries.truncate(limit);
        let next_before = more.then(|| entries.last().map(|entry| entry.id)).flatten();
        Ok(json!({
            "priority_revision": revision,
            "evaluated_at": at,
            "entries": entries.iter().map(|entry| entry.listed(at)).collect::<Vec<_>>(),
            "next_before": next_before,
        }))
    }

    /// Lists the revision of one kind of account setting, every configured account
    /// with its record, and every stored record, including one of an account
    /// removed from the configuration.
    fn setting_list<S: AccountSetting>(&self, peer: Option<u32>) -> Result<Value, &'static str> {
        let settings = self.current_settings()?;
        let (revision, records) = self
            .store
            .lock()
            .map_err(|_| "internal_error")?
            .settings::<S>()
            .map_err(priority_error)?;
        let writers = &settings.config.priority.writer_uids;
        let mut accounts: Vec<&str> = Vec::new();
        for source in &settings.config.sources {
            if !accounts.contains(&source.account.as_str()) {
                accounts.push(source.account.as_str());
            }
        }
        let accounts: Vec<Value> = accounts
            .iter()
            .map(|account| {
                let mut row = json!({"account":account});
                row[S::KIND] = json!(records.iter().find(|record| S::account(record) == *account));
                row
            })
            .collect();
        let mut value = json!({
            "writes_enabled": !writers.is_empty(),
            "can_write": peer.is_some_and(|uid| writers.contains(&uid)),
            "accounts": accounts,
        });
        value[format!("{}_revision", S::KIND)] = json!(revision);
        value[format!("{}s", S::KIND)] = json!(records);
        Ok(value)
    }

    /// Lists plan prices (`plan_list`).
    pub(crate) fn plan_list(&self, peer: Option<u32>) -> Result<Value, &'static str> {
        self.setting_list::<plan::SetPlan>(peer)
    }

    /// Lists display names (`label_list`), with the evaluation time.
    pub(crate) fn label_list(&self, peer: Option<u32>) -> Result<Value, &'static str> {
        let mut value = self.setting_list::<label::SetLabel>(peer)?;
        value["evaluated_at"] = json!(now());
        Ok(value)
    }

    /// Applies one authorized plan or label set or clear under compare-and-set.
    pub(crate) fn setting_change<S: AccountSetting>(
        &self,
        change: setting::Change<S>,
        peer: Option<u32>,
    ) -> Result<Value, &'static str> {
        self.setting_change_at(change, peer, now())
    }

    /// Applies an account setting write at one server clock.
    fn setting_change_at<S: AccountSetting>(
        &self,
        change: setting::Change<S>,
        peer: Option<u32>,
        at: f64,
    ) -> Result<Value, &'static str> {
        let settings = self.current_settings()?;
        let writers = &settings.config.priority.writer_uids;
        if writers.is_empty() {
            return Err("priority_writes_disabled");
        }
        let actor = peer
            .filter(|uid| writers.contains(uid))
            .ok_or("unauthorized")?;
        let mut store = self.store.lock().map_err(|_| "internal_error")?;
        if let Some(result) = store
            .setting_replay(&change, actor)
            .map_err(priority_error)?
        {
            return Ok(result);
        }
        if !settings
            .config
            .sources
            .iter()
            .any(|source| source.account.as_str() == change.account)
        {
            return Err("unknown_account");
        }
        let result = store
            .setting_write(&change, actor, at)
            .map_err(priority_error)?;
        if result["status"] == "applied" && result["replayed"] == false {
            eprintln!(
                "quota {kind}: revision {} account {} {} by uid {actor}",
                result[format!("{}_revision", S::KIND)],
                change.account,
                if change.set.is_some() { "set" } else { "clear" },
                kind = S::KIND,
            );
        }
        Ok(result)
    }

    /// Reads one page of a plan or label audit, newest first.
    pub(crate) fn setting_audit<S: AccountSetting>(
        &self,
        limit: Option<u32>,
        before: Option<i64>,
    ) -> Result<Value, &'static str> {
        let limit = limit.map_or(setting::AUDIT_DEFAULT_LIMIT, |limit| limit as usize);
        if limit == 0 || limit > setting::AUDIT_MAX_LIMIT || before.is_some_and(|id| id < 1) {
            return Err("invalid_request");
        }
        let store = self.store.lock().map_err(|_| "internal_error")?;
        let (revision, _) = store.settings::<S>().map_err(priority_error)?;
        let mut entries = store
            .setting_audit::<S>(before, limit + 1)
            .map_err(priority_error)?;
        let more = entries.len() > limit;
        entries.truncate(limit);
        let next_before = more.then(|| entries.last().map(|entry| entry.id)).flatten();
        let mut value = json!({
            "evaluated_at": now(),
            "entries": entries,
            "next_before": next_before,
        });
        value[format!("{}_revision", S::KIND)] = json!(revision);
        Ok(value)
    }

    /// Runs collections without overlap until shutdown, preserving the configured cadence.
    pub(crate) async fn poll(self: Arc<Self>, mut shutdown: watch::Receiver<bool>) {
        loop {
            if *shutdown.borrow() {
                return;
            }
            tokio::select! {
                _ = shutdown.changed() => return,
                result = self.collect_round() => {
                    if let Err(code) = result { eprintln!("quota collection: {code}"); }
                }
            }
            self.redeem_housekeeping();
            let interval = match self.settings.lock() {
                Ok(settings) => settings.config.interval_seconds,
                Err(_) => return,
            };
            tokio::select! {
                _ = shutdown.changed() => return,
                _ = tokio::time::sleep(Duration::from_secs(interval)) => {}
            }
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    reason = "Explicit synthetic regression assertions"
)]
#[allow(clippy::items_after_test_module, reason = "existing file layout")]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// Case-sensitive provider aliases survive projection; missing bounds cannot confirm quota.
    #[test]
    fn projection_preserves_provider_ids_and_requires_observation_bounds() {
        let text = ["Claude", "claude", "1gateway"]
            .iter()
            .map(|provider| {
                format!(
                    "[[sources]]\naccount='acct'\nprovider='{provider}'\nauth_family='openai'\ncredential='native:codex'\nnative_directory='/synthetic'\nlimits_source='none'\nmodels=[{{ id='a' }}]\n[sources.harness]\nid='codex'\nbinary='/bin/true'\n"
                )
            })
            .collect::<String>();
        let config = QuotaConfig::parse(&text).unwrap();
        let account: AccountId = "acct".parse().unwrap();
        let mut history = AccountQuotaHistory {
            reset_credits: Default::default(),
            credit_balance: None,
            identity: None,
            pace_anchors: BTreeMap::new(),
            probe_failures: Vec::new(),
            revision: 1,
            windows: vec![StoredWindow {
                id: 1,
                runtime: "Claude".into(),
                lane: "a".into(),
                window: "hour".into(),
                target: None,
                source: "fixture".into(),
                remaining_percent: Some(80.0),
                reset_at: Some(2000.0),
                observed_at: Some(900.0),
                valid_until: Some(1500.0),
                models: Some(BTreeSet::from(["a".into()])),
            }],
            latches: vec![],
        };
        let view = account_view(&account, history.clone(), &config, 1000.0, None).unwrap();
        assert_eq!(
            view.models
                .iter()
                .map(|model| model.provider.as_str())
                .collect::<BTreeSet<_>>(),
            BTreeSet::from(["Claude", "claude", "1gateway"])
        );
        assert!(view.models.iter().all(|model| model.state == "known"));
        assert_eq!(
            view.models[0].state_validity,
            StateValidity::Until { at: 1500.0 }
        );
        assert!(view.windows[0].forecast.known);
        let stale = account_view(&account, history.clone(), &config, 1501.0, None).unwrap();
        assert!(!stale.windows[0].forecast.known);
        assert_eq!(stale.windows[0].forecast.reset_at, None);
        assert_eq!(stale.windows[0].last_reset_at, Some(2000.0));
        for (observed, valid) in [(None, Some(1500.0)), (Some(900.0), None), (None, None)] {
            history.windows[0].observed_at = observed;
            history.windows[0].valid_until = valid;
            let view = account_view(&account, history.clone(), &config, 1000.0, None).unwrap();
            assert!(view.models.iter().all(|model| model.state == "unknown"));
            assert_eq!(view.models[0].state_validity, StateValidity::Unknown);
            assert!(!view.windows[0].forecast.known);
            assert!(view.windows[0].evaluation.is_none());
            assert_eq!(view.windows[0].last_remaining_percent, Some(80.0));
            assert_eq!(view.windows[0].last_reset_at, Some(2000.0));
        }
    }

    /// Clock boundaries respect all windows and keep durable latches independent of sample expiry.
    #[test]
    fn model_state_validity_covers_windows_resets_and_latches() {
        let config = QuotaConfig::parse(
            "[[sources]]\naccount='acct'\nprovider='codex'\nauth_family='openai'\ncredential='native:codex'\nnative_directory='/synthetic'\nlimits_source='none'\nmodels=[{ id='a' }]\n[sources.harness]\nid='codex'\nbinary='/bin/true'\n",
        ).unwrap();
        let account: AccountId = "acct".parse().unwrap();
        let window = |name: &str, remaining, valid, reset| StoredWindow {
            id: 1,
            runtime: "codex".into(),
            lane: "a".into(),
            window: name.into(),
            target: None,
            source: "fixture".into(),
            remaining_percent: Some(remaining),
            reset_at: reset,
            observed_at: Some(100.0),
            valid_until: Some(valid),
            models: Some(BTreeSet::from(["a".into()])),
        };
        let latch = |name: &str, reset| ExhaustionLatch {
            lane: "a".into(),
            source: "fixture".into(),
            window: name.into(),
            observed_at: 100.0,
            reset_at: reset,
            models: Some(BTreeSet::from(["a".into()])),
        };
        let mut history = AccountQuotaHistory {
            reset_credits: Default::default(),
            credit_balance: None,
            identity: None,
            pace_anchors: BTreeMap::new(),
            probe_failures: Vec::new(),
            revision: 1,
            windows: vec![
                window("limiting", 20.0, 600.0, Some(1000.0)),
                window("other", 80.0, 300.0, Some(700.0)),
            ],
            latches: vec![],
        };
        let view = account_view(&account, history.clone(), &config, 200.0, None).unwrap();
        assert_eq!(view.models[0].state, "known");
        assert_eq!(
            view.models[0].limiting_window.as_ref().unwrap()["window"],
            "limiting"
        );
        assert_eq!(
            view.models[0].state_validity,
            StateValidity::Until { at: 300.0 }
        );
        let at_expiry = account_view(&account, history.clone(), &config, 300.0, None).unwrap();
        assert_eq!(at_expiry.models[0].state, "known");
        assert_eq!(
            at_expiry.models[0].state_validity,
            StateValidity::Until { at: 300.0 }
        );
        let expired = account_view(&account, history.clone(), &config, 301.0, None).unwrap();
        assert_eq!(expired.models[0].state, "unknown");
        assert_eq!(expired.models[0].state_validity, StateValidity::Unknown);

        history.windows[1].valid_until = Some(600.0);
        history.windows[1].reset_at = Some(250.0);
        let before_reset = account_view(&account, history.clone(), &config, 200.0, None).unwrap();
        assert_eq!(
            before_reset.models[0].state_validity,
            StateValidity::Until { at: 250.0 }
        );
        let at_reset = account_view(&account, history.clone(), &config, 250.0, None).unwrap();
        assert_eq!(at_reset.models[0].state, "unknown");

        history.windows[0].remaining_percent = Some(0.0);
        let zero = account_view(&account, history.clone(), &config, 200.0, None).unwrap();
        assert_eq!(zero.models[0].state, "exhausted");
        assert_eq!(
            zero.models[0].state_validity,
            StateValidity::Until { at: 250.0 }
        );
        let zero_after_reset =
            account_view(&account, history.clone(), &config, 250.0, None).unwrap();
        assert_eq!(zero_after_reset.models[0].state, "unknown");

        for sample in &mut history.windows {
            sample.valid_until = Some(150.0);
        }
        history.latches = vec![latch("limiting", Some(500.0)), latch("other", Some(400.0))];
        let held = account_view(&account, history.clone(), &config, 200.0, None).unwrap();
        assert_eq!(held.models[0].state, "exhausted");
        assert_eq!(
            held.models[0].state_validity,
            StateValidity::Until { at: 400.0 }
        );
        let after_one = account_view(&account, history.clone(), &config, 400.0, None).unwrap();
        assert_eq!(after_one.models[0].state, "exhausted");
        assert_eq!(
            after_one.models[0].state_validity,
            StateValidity::Until { at: 500.0 }
        );
        let after_both = account_view(&account, history.clone(), &config, 500.0, None).unwrap();
        assert_eq!(after_both.models[0].state, "unknown");
        history.latches.push(latch("no-reset", None));
        let no_reset = account_view(&account, history, &config, 10000.0, None).unwrap();
        assert_eq!(no_reset.models[0].state, "exhausted");
        assert_eq!(
            no_reset.models[0].state_validity,
            StateValidity::LatchedNoReset
        );
        assert_eq!(
            serde_json::to_value(&no_reset.models[0].state_validity).unwrap(),
            json!({"kind":"latched_no_reset"})
        );
    }

    /// A state deadline does not freeze time-dependent quota scores or risk.
    #[test]
    fn state_deadline_does_not_freeze_forecast() {
        let config = QuotaConfig::parse(
            "[[sources]]\naccount='acct'\nprovider='codex'\nauth_family='openai'\ncredential='native:codex'\nnative_directory='/synthetic'\nlimits_source='none'\nmodels=[{ id='a' }]\n[sources.harness]\nid='codex'\nbinary='/bin/true'\n",
        ).unwrap();
        let account: AccountId = "acct".parse().unwrap();
        let window = |id, remaining, observed| StoredWindow {
            id,
            runtime: "codex".into(),
            lane: "a".into(),
            window: "hour".into(),
            target: None,
            source: "fixture".into(),
            remaining_percent: Some(remaining),
            reset_at: Some(13600.0),
            observed_at: Some(observed),
            valid_until: Some(13000.0),
            models: Some(BTreeSet::from(["a".into()])),
        };
        let history = AccountQuotaHistory {
            reset_credits: Default::default(),
            credit_balance: None,
            identity: None,
            pace_anchors: BTreeMap::new(),
            probe_failures: Vec::new(),
            revision: 1,
            windows: vec![window(2, 40.0, 10000.0), window(1, 100.0, 6400.0)],
            latches: vec![],
        };
        let first = account_view(&account, history.clone(), &config, 10000.0, None).unwrap();
        let later = account_view(&account, history, &config, 11200.0, None).unwrap();
        assert_eq!(
            first.models[0].state_validity,
            StateValidity::Until { at: 13000.0 }
        );
        assert_eq!(
            later.models[0].state_validity,
            StateValidity::Until { at: 13000.0 }
        );
        assert_eq!(first.models[0].state, "known");
        assert_eq!(later.models[0].state, "known");
        assert_ne!(first.models[0].quota_score, later.models[0].quota_score);
        assert_eq!(first.models[0].risk, "medium");
        assert_eq!(later.models[0].risk, "low");
    }

    /// An overflowing burn defers only its model, preserving other accounts and exhaustion latches.
    #[test]
    fn nonfinite_burn_does_not_discard_other_accounts() {
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let config_path = root.path().join("config.toml");
        let text = ["acct-bad", "acct-good", "acct-exhausted"]
            .iter()
            .map(|account| format!("[[sources]]\naccount='{account}'\nprovider='codex'\nauth_family='openai'\ncredential='native:codex'\nnative_directory='/synthetic'\nmodels=[{{ id='a' }}]\n[sources.harness]\nid='codex'\nbinary='/bin/true'\n[sources.collector]\ncommand='/bin/true'\nsource='fixture'\n"))
            .collect::<String>();
        std::fs::write(&config_path, text).unwrap();
        let engine = Engine::open(&root.path().join("home"), &config_path).unwrap();
        let scope = CollectorScope {
            runtime: "codex".into(),
            source: "fixture".into(),
            models: BTreeSet::from(["a".into()]),
        };
        for (name, remaining, observed) in [
            ("acct-bad", 100.0, 0.0),
            ("acct-bad", 80.0, 1e-305),
            ("acct-good", 50.0, 0.0),
            ("acct-exhausted", 0.0, 0.0),
        ] {
            let account: AccountId = name.parse().unwrap();
            let reset = if name == "acct-bad" { 2e-305 } else { 2000.0 };
            let raw = json!({"version":1,"windows":[{"pool":"a","window":"hour","models":["a"],
                "remaining_percent":remaining,"observed_at":observed,"valid_until":1000.0,"reset_at":reset}]});
            let snapshot =
                normalize_collector_output(&account, &scope, &raw, 1.0, 256, 256).unwrap();
            engine
                .store
                .lock()
                .unwrap()
                .record_snapshot("codex", &snapshot, 1000, 1e-305)
                .unwrap();
        }
        let result = engine.snapshot_at(&[], None, 1e-305).unwrap();
        let accounts = result["accounts"].as_array().unwrap();
        let account = |name: &str| {
            accounts
                .iter()
                .find(|account| account["account"] == name)
                .unwrap()
        };
        let bad = account("acct-bad");
        assert_eq!(bad["models"][0]["state"], "unknown");
        assert_eq!(bad["windows"][0]["forecast"]["known"], true);
        assert_eq!(bad["windows"][0]["forecast"]["remaining_percent"], 80.0);
        assert!(bad["windows"][0]["forecast"]["burn_percent_per_hour"].is_null());
        assert!(bad["windows"][0]["forecast"]["sustainable_percent_per_hour"].is_null());
        assert!(bad["windows"][0]["evaluation"].is_null());
        assert_eq!(account("acct-good")["models"][0]["state"], "known");
        assert_eq!(account("acct-exhausted")["models"][0]["state"], "exhausted");
        assert_eq!(
            account("acct-exhausted")["models"][0]["state_validity"]["at"],
            2000.0
        );
        let mut overflow = engine
            .snapshot_at(&["acct-bad".into()], Some("a"), 1e-305)
            .unwrap();
        overflow["source_epoch"] = json!("00000000000000000000000000000000");
        overflow["config_revision"] =
            json!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let expected: Value =
            serde_json::from_str(include_str!("../tests/fixtures/overflow-snapshot-v2.json"))
                .unwrap();
        let wire = serde_json::to_vec(&json!({"version":1,"result":overflow})).unwrap();
        let decoded: Value = serde_json::from_slice(&wire).unwrap();
        assert_eq!(decoded, expected);
    }

    /// An unrepresentable sustainable estimate alone does not invalidate the Run ranker's score.
    #[test]
    fn nonfinite_sustainable_rate_keeps_usable_score() {
        let config = QuotaConfig::parse(
            "[[sources]]\naccount='acct'\nprovider='codex'\nauth_family='openai'\ncredential='native:codex'\nnative_directory='/synthetic'\nlimits_source='none'\nmodels=[{ id='a' }]\n[sources.harness]\nid='codex'\nbinary='/bin/true'\n",
        ).unwrap();
        let account: AccountId = "acct".parse().unwrap();
        let reset = f64::from_bits(1);
        let history = AccountQuotaHistory {
            reset_credits: Default::default(),
            credit_balance: None,
            identity: None,
            pace_anchors: BTreeMap::new(),
            probe_failures: Vec::new(),
            revision: 1,
            windows: vec![StoredWindow {
                id: 1,
                runtime: "codex".into(),
                lane: "a".into(),
                window: "hour".into(),
                target: None,
                source: "fixture".into(),
                remaining_percent: Some(80.0),
                reset_at: Some(reset),
                observed_at: Some(0.0),
                valid_until: Some(1.0),
                models: Some(BTreeSet::from(["a".into()])),
            }],
            latches: vec![],
        };
        let view = account_view(&account, history, &config, 0.0, None).unwrap();
        assert_eq!(view.models[0].state, "known");
        assert_eq!(
            view.models[0].state_validity,
            StateValidity::Until { at: reset }
        );
        assert_eq!(view.models[0].quota_score, Some(1.6));
        assert!(
            view.windows[0]
                .forecast
                .sustainable_percent_per_hour
                .is_none()
        );
        assert!(view.windows[0].evaluation.is_some());
    }

    /// Equal signed-zero slacks use the earlier reset, matching Run's ranker.
    #[test]
    fn signed_zero_slack_uses_reset_tie_break() {
        let config = QuotaConfig::parse(
            "[[sources]]\naccount='acct'\nprovider='codex'\nauth_family='openai'\ncredential='native:codex'\nnative_directory='/synthetic'\nlimits_source='none'\nmodels=[{ id='a' }]\n[sources.harness]\nid='codex'\nbinary='/bin/true'\n",
        ).unwrap();
        let account: AccountId = "acct".parse().unwrap();
        let window = |id, name: &str, remaining, observed, reset| StoredWindow {
            id,
            runtime: "codex".into(),
            lane: "a".into(),
            window: name.into(),
            target: None,
            source: "fixture".into(),
            remaining_percent: Some(remaining),
            reset_at: Some(reset),
            observed_at: Some(observed),
            valid_until: Some(15000.0),
            models: Some(BTreeSet::from(["a".into()])),
        };
        let history = AccountQuotaHistory {
            reset_credits: Default::default(),
            credit_balance: None,
            identity: None,
            pace_anchors: BTreeMap::new(),
            probe_failures: Vec::new(),
            revision: 1,
            windows: vec![
                window(3, "early", 50.0, 10000.0, 11800.0),
                window(2, "later", f64::from_bits(1), 10000.0, 13600.0),
                window(1, "later", f64::from_bits(3), 6400.0, 13600.0),
            ],
            latches: vec![],
        };
        let view = account_view(&account, history, &config, 10000.0, None).unwrap();
        let early = view
            .windows
            .iter()
            .find(|window| window.window == "early")
            .unwrap();
        let later = view
            .windows
            .iter()
            .find(|window| window.window == "later")
            .unwrap();
        assert!(early.evaluation.as_ref().unwrap().slack.is_sign_positive());
        assert!(later.evaluation.as_ref().unwrap().slack.is_sign_negative());
        assert_eq!(view.models[0].state, "known");
        assert_eq!(
            view.models[0].limiting_window.as_ref().unwrap()["window"],
            "early"
        );
        assert_eq!(view.models[0].reset_at, Some(11800.0));
        assert_eq!(view.models[0].risk, "low");
        assert_eq!(view.models[0].quota_score, Some(1.0));
    }

    /// Shared physical windows govern only the model lanes named on each window.
    #[test]
    fn projection_preserves_window_membership_and_latched_exhaustion() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let account: AccountId = "acct".parse().unwrap();
        let config = QuotaConfig::parse(
            r#"
[[sources]]
account = "acct"
provider = "codex"
auth_family = "openai"
credential = "native:codex"
native_directory = "/synthetic"
limits_source = "none"
models = [{ id = "a" }, { id = "b" }]
[sources.harness]
id = "codex"
binary = "/bin/true"
"#,
        )
        .unwrap();
        let mut store = QuotaStore::open(&dir.path().join("quota.sqlite")).unwrap();
        store.register_account(&account).unwrap();
        let scope = CollectorScope {
            runtime: "codex".into(),
            source: "fixture".into(),
            models: BTreeSet::from(["a".into(), "b".into()]),
        };
        let raw = json!({"version":1,"windows":[
            {"pool":"shared","window":"hour","models":["a","b"],"remaining_percent":80,"observed_at":900,"valid_until":1500,"reset_at":2000},
            {"pool":"shared","window":"week","models":["b"],"remaining_percent":0,"observed_at":900,"valid_until":1500,"reset_at":3000}
        ]});
        let snapshot =
            normalize_collector_output(&account, &scope, &raw, 1000.0, 256, 256).unwrap();
        store
            .record_snapshot("codex", &snapshot, 1000, 1000.0)
            .unwrap();
        let view = account_view(
            &account,
            store.read_account(&account).unwrap(),
            &config,
            1000.0,
            None,
        )
        .unwrap();
        assert_eq!(view.windows.len(), 2);
        assert_eq!(view.models[0].model, "a");
        assert_eq!(view.models[0].state, "known");
        assert_eq!(view.models[1].model, "b");
        assert_eq!(view.models[1].state, "exhausted");
        assert_eq!(view.models[1].exhausted_until, Some(3000.0));
        assert_eq!(
            view.models[1].limiting_window.as_ref().unwrap()["window"],
            "week"
        );
        assert_eq!(view.models[0].pools, vec!["acct::shared"]);
        let expired = account_view(
            &account,
            store.read_account(&account).unwrap(),
            &config,
            3001.0,
            None,
        )
        .unwrap();
        assert_eq!(expired.models[1].state, "unknown");
    }

    /// A fresh zero wins over an equally constrained positive window; unknown evidence defers it.
    #[test]
    fn projection_matches_exhausted_and_unknown_ordering() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let account: AccountId = "acct".parse().unwrap();
        let config = QuotaConfig::parse(
            r#"
[[sources]]
account = "acct"
provider = "codex"
auth_family = "openai"
credential = "native:codex"
native_directory = "/synthetic"
limits_source = "none"
models = [{ id = "a" }]
[sources.harness]
id = "codex"
binary = "/bin/true"
"#,
        )
        .unwrap();
        let mut store = QuotaStore::open(&dir.path().join("quota.sqlite")).unwrap();
        store.register_account(&account).unwrap();
        for (source, remaining, observed, reset) in [
            ("b", Some(100), 6400, 20800),
            ("a", Some(0), 9000, 30000),
            ("b", Some(10), 10000, 20800),
        ] {
            let scope = CollectorScope {
                runtime: "codex".into(),
                source: source.into(),
                models: BTreeSet::from(["a".into()]),
            };
            let raw = json!({"version":1,"windows":[{"pool":"shared","window":"hour","models":["a"],
                "remaining_percent":remaining,"observed_at":observed,"valid_until":40000,"reset_at":reset}]});
            let snapshot =
                normalize_collector_output(&account, &scope, &raw, observed as f64, 256, 256)
                    .unwrap();
            store
                .record_snapshot("codex", &snapshot, 1000, observed as f64)
                .unwrap();
        }
        let view = account_view(
            &account,
            store.read_account(&account).unwrap(),
            &config,
            10000.0,
            None,
        )
        .unwrap();
        assert_eq!(view.models[0].state, "exhausted");
        assert_eq!(view.models[0].remaining_percent, Some(0.0));
        assert_eq!(view.models[0].exhausted_until, Some(30000.0));
        assert_eq!(
            view.models[0].limiting_window.as_ref().unwrap()["source"],
            "a"
        );
        let scope = CollectorScope {
            runtime: "codex".into(),
            source: "c".into(),
            models: BTreeSet::from(["a".into()]),
        };
        let raw = json!({"version":1,"windows":[{"pool":"shared","window":"hour","models":["a"],
            "remaining_percent":null,"observed_at":10000,"valid_until":40000,"reset_at":30000}]});
        let snapshot =
            normalize_collector_output(&account, &scope, &raw, 10000.0, 256, 256).unwrap();
        store
            .record_snapshot("codex", &snapshot, 1000, 10000.0)
            .unwrap();
        let unknown = account_view(
            &account,
            store.read_account(&account).unwrap(),
            &config,
            10000.0,
            None,
        )
        .unwrap();
        assert_eq!(unknown.models[0].state, "unknown");
        assert!(unknown.models[0].limiting_window.is_none());
    }

    /// A model filter narrows the response before enforcing the projection budget.
    #[test]
    fn model_scope_is_applied_before_view_budget() {
        let mut text = String::new();
        for provider in 0..17 {
            let models = (0..256)
                .map(|model| format!("{{ id = \"model-{provider}-{model}\" }}"))
                .collect::<Vec<_>>()
                .join(",");
            text.push_str(&format!("[[sources]]\naccount='acct'\nprovider='p{provider}'\nauth_family='openai'\ncredential='native:codex'\nnative_directory='/synthetic'\nlimits_source='none'\nmodels=[{models}]\n[sources.harness]\nid='codex'\nbinary='/bin/true'\n"));
        }
        let config = QuotaConfig::parse(&text).unwrap();
        let account: AccountId = "acct".parse().unwrap();
        let history = AccountQuotaHistory {
            reset_credits: Default::default(),
            credit_balance: None,
            identity: None,
            pace_anchors: BTreeMap::new(),
            probe_failures: Vec::new(),
            revision: 0,
            windows: Vec::new(),
            latches: Vec::new(),
        };
        assert!(matches!(
            account_view(&account, history.clone(), &config, 1.0, None),
            Err("response_too_large")
        ));
        let narrow = account_view(&account, history, &config, 1.0, Some("model-1-2")).unwrap();
        assert_eq!(narrow.models.len(), 1);
        assert_eq!(narrow.models[0].model, "model-1-2");
    }

    /// A read waiting for the store must keep its configuration revision pinned.
    #[test]
    fn snapshot_pins_configuration_until_store_read_finishes() {
        use std::sync::TryLockError;
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let home = root.path().join("home");
        let config = root.path().join("config.toml");
        std::fs::write(&config, "").unwrap();
        let engine = Engine::open(&home, &config).unwrap();
        let original = engine.settings.lock().unwrap().revision.clone();
        let store_guard = engine.store.lock().unwrap();
        let reader = Arc::clone(&engine);
        let reading = std::thread::spawn(move || reader.snapshot(&[], None));
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let pinned = loop {
            if matches!(engine.settings.try_lock(), Err(TryLockError::WouldBlock)) {
                std::thread::sleep(Duration::from_millis(20));
                if matches!(engine.settings.try_lock(), Err(TryLockError::WouldBlock)) {
                    break true;
                }
            }
            if std::time::Instant::now() >= deadline {
                break false;
            }
            std::thread::yield_now();
        };
        drop(store_guard);
        let result = reading.join().unwrap().unwrap();
        assert!(
            pinned,
            "snapshot released its configuration before reading the store"
        );
        assert_eq!(result["config_revision"], original);
    }

    const REDEEM_CONFIG: &str = r#"
[[sources]]
account = "fixture"
provider = "glm"
auth_family = "zai"
credential = "file:/synthetic/credential"
execution = "external"
models = [{ id = "model-a" }]
[sources.harness]
id = "claude-code"
binary = "/bin/true"
[sources.collector]
command = "/bin/true"
source = "fixture-source"
[sources.redeem]
command = "/bin/true"
instance = "fixture-instance"
"#;

    /// Opens an engine whose one account has a redemption binding and a usable credit.
    fn redeem_fixture() -> (tempfile::TempDir, Arc<Engine>, PathBuf, AccountId) {
        use crate::quota::{
            NormalizedQuotaSnapshot, ResetCredit, ResetCreditSnapshot, ResetCredits,
        };
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let config = root.path().join("config.toml");
        std::fs::write(&config, REDEEM_CONFIG).unwrap();
        let engine = Engine::open(&root.path().join("home"), &config).unwrap();
        let account = AccountId::from_str("fixture").unwrap();
        let at = now() - 5.0;
        let snapshot = NormalizedQuotaSnapshot {
            account: account.clone(),
            models: Vec::new(),
            credit_balance: None,
            identity: None,
            reset_credits: ResetCreditSnapshot {
                observed_at: Some(at),
                inventory: ResetCredits {
                    known: true,
                    available_count: Some(1),
                    credits: vec![ResetCredit {
                        id: "credit-a".into(),
                        provider_kind: "FIVE_HOUR".into(),
                        label: "Fixture".into(),
                        scope: "five_hour".into(),
                        resets_left: None,
                        usable_now: Some(true),
                        granted_at: None,
                        expires_at: None,
                    }],
                },
            },
        };
        engine
            .store
            .lock()
            .unwrap()
            .record_snapshot("glm", &snapshot, 10, at)
            .unwrap();
        (root, engine, config, account)
    }

    /// Unchanged configuration needs no account writes. Bad edits preserve the last plan.
    #[test]
    fn reload_only_registers_accounts_after_valid_config_changes() {
        let (_root, engine, path, _) = redeem_fixture();
        let revision = engine.settings.lock().unwrap().revision.clone();
        let database = rusqlite::Connection::open(engine.home.join("quota.sqlite")).unwrap();
        database
            .execute_batch(
                "CREATE TRIGGER reject_repeat_registration BEFORE INSERT ON provider_accounts
                 WHEN NEW.account_id = 'fixture' BEGIN SELECT RAISE(ABORT, 'repeated account'); END;",
            )
            .unwrap();
        let original = engine.settings.lock().unwrap().clone();
        assert!(Arc::ptr_eq(&engine.reload().unwrap(), &original));

        std::fs::write(&path, "interval_seconds = 0").unwrap();
        assert_eq!(
            engine.reload().err().as_deref(),
            Some("config_bounds_invalid")
        );
        assert_eq!(engine.current_settings().unwrap().revision, revision);
        assert_eq!(
            engine.snapshot(&[], None).unwrap()["config_revision"],
            revision
        );

        let added = REDEEM_CONFIG
            .replace("\"fixture\"", "\"second\"")
            .replace("fixture-instance", "second-instance");
        std::fs::write(&path, format!("{REDEEM_CONFIG}\n{added}")).unwrap();
        let changed = engine.reload().unwrap();
        assert_ne!(changed.revision, revision);
        assert_eq!(changed.sources.len(), 2);
        assert_eq!(
            engine.snapshot(&[], None).unwrap()["config_revision"],
            changed.revision
        );

        std::fs::write(&path, REDEEM_CONFIG).unwrap();
        let restored = engine.reload().unwrap();
        assert_eq!(restored.revision, revision);
        assert_eq!(restored.sources.len(), 1);
    }

    /// A trigger exists only while a request waits for a launcher: expiry and a claim
    /// made behind the service's back both remove it.
    #[test]
    fn redeem_trigger_is_removed_when_no_request_waits() {
        let (_root, engine, _config, account) = redeem_fixture();
        let revision = engine.settings.lock().unwrap().revision.clone();
        let trigger = engine.home.join("redeem/fixture-instance.pending");
        let one = "11111111-1111-4111-8111-111111111111";
        let two = "22222222-2222-4222-8222-222222222222";
        let pending = engine.redeem_request("fixture", "credit-a", one).unwrap();
        assert_eq!(pending["state"], "pending");
        assert!(trigger.exists());
        // The time limit ends the unclaimed request; housekeeping clears its trigger.
        let late = now() + crate::store::REDEEM_CLAIM_TTL_SECONDS + 1.0;
        assert_eq!(
            engine
                .store
                .lock()
                .unwrap()
                .redeem_status(one, late)
                .unwrap()
                .state,
            "failed"
        );
        assert!(trigger.exists());
        engine.redeem_housekeeping();
        assert!(!trigger.exists());
        assert_eq!(
            engine.redeem_status(one).unwrap()["reason"],
            "executor_unavailable"
        );

        let pending = engine.redeem_request("fixture", "credit-a", two).unwrap();
        assert_eq!(pending["state"], "pending");
        assert!(trigger.exists());
        engine
            .store
            .lock()
            .unwrap()
            .redeem_claim(&account, &revision, now())
            .unwrap()
            .unwrap();
        // Repeating the request neither re-arms a taken request nor leaves a trigger.
        assert_eq!(
            engine.redeem_request("fixture", "credit-a", two).unwrap(),
            pending
        );
        assert!(!trigger.exists());
        assert_eq!(
            engine.redeem_claim("fixture").unwrap()["request"],
            Value::Null
        );
    }

    /// A request is pinned to the configuration it was admitted under. After any change
    /// it is not handed out, and the trigger of its former launcher instance is removed
    /// although that instance is no longer configured.
    #[test]
    fn redeem_request_is_not_handed_out_after_its_binding_changed() {
        let (_root, engine, config, _account) = redeem_fixture();
        let old_trigger = engine.home.join("redeem/fixture-instance.pending");
        let one = "11111111-1111-4111-8111-111111111111";
        assert_eq!(
            engine.redeem_request("fixture", "credit-a", one).unwrap()["state"],
            "pending"
        );
        assert!(old_trigger.exists());
        std::fs::write(
            &config,
            REDEEM_CONFIG.replace("fixture-instance", "renamed-instance"),
        )
        .unwrap();
        assert_eq!(
            engine.redeem_claim("fixture").unwrap()["request"],
            Value::Null
        );
        let ended = engine.redeem_status(one).unwrap();
        assert_eq!(ended["state"], "failed");
        assert_eq!(ended["reason"], "binding_changed");
        assert!(!old_trigger.exists());
        assert!(!engine.home.join("redeem/renamed-instance.pending").exists());

        // An unchanged binding is handed out with the pinned revision and a token.
        let (_root, engine, _config, _account) = redeem_fixture();
        engine.redeem_request("fixture", "credit-a", one).unwrap();
        let claim = engine.redeem_claim("fixture").unwrap()["request"].clone();
        assert_eq!(claim["request_id"], one);
        assert_eq!(
            claim["config_revision"],
            engine.settings.lock().unwrap().revision.as_str()
        );
        assert_eq!(claim["claim_token"].as_str().unwrap().len(), 32);
    }

    /// Two services cannot share a home and collect the same configured sources concurrently.
    #[test]
    fn service_home_has_one_live_owner() {
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let home = root.path().join("home");
        let config = root.path().join("config.toml");
        std::fs::write(&config, "").unwrap();
        let first = Engine::open(&home, &config).unwrap();
        assert!(matches!(Engine::open(&home, &config), Err(code) if code == "home_already_owned"));
        drop(first);
        assert!(Engine::open(&home, &config).is_ok());
    }

    /// Produces the fixed synthetic snapshot used by the consumer contract fixture.
    /// Capacity applies configured multipliers to stored observations and omits account identities.
    #[test]
    fn capacity_ranks_stored_observations_without_accounts() {
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let home = root.path().join("home");
        let config_path = root.path().join("config.toml");
        let source = |account: &str, provider: &str, weight: f64| {
            format!(
                "[[sources]]\naccount = \"{account}\"\nprovider = \"{provider}\"\nauth_family = \"openai\"\ncredential = \"native:codex\"\nnative_directory = \"/synthetic\"\npriority_multiplier = {weight:?}\nmodels = [{{ id = \"model-a\" }}]\n[sources.harness]\nid = \"codex\"\nbinary = \"/bin/true\"\n[sources.collector]\ncommand = \"/bin/true\"\nsource = \"fixture-source\"\n"
            )
        };
        std::fs::write(
            &config_path,
            [
                source("private-one", "alpha", 3.0),
                source("private-two", "beta", 1.0),
            ]
            .concat(),
        )
        .unwrap();
        let engine = Engine::open(&home, &config_path).unwrap();
        let scope = CollectorScope {
            runtime: "codex".into(),
            source: "fixture-source".into(),
            models: BTreeSet::from(["model-a".into()]),
        };
        for (name, remaining) in [("private-one", 50), ("private-two", 90)] {
            let account: AccountId = name.parse().unwrap();
            let raw = json!({"version":1,"windows":[{"pool":"primary","window":"five_hour",
                "models":["model-a"],"remaining_percent":remaining,"observed_at":10000,
                "valid_until":10900,"reset_at":20000}]});
            let snapshot =
                normalize_collector_output(&account, &scope, &raw, 10000.0, 256, 256).unwrap();
            engine
                .store
                .lock()
                .unwrap()
                .record_snapshot("codex", &snapshot, 1000, 10000.0)
                .unwrap();
        }
        let capacity = engine.capacity_at(None, 10000.0).unwrap();
        assert_eq!(capacity["schema_version"], 1);
        assert_eq!(capacity["coverage"]["state"], "unknown");
        assert_eq!(capacity["coverage"]["incomplete"], true);
        // Same quota score per account; the 3x account weight puts alpha first.
        assert_eq!(capacity["providers"][0]["provider"], "alpha");
        assert_eq!(capacity["providers"][1]["provider"], "beta");
        let alpha = &capacity["providers"][0]["models"][0];
        assert_eq!(alpha["status"], "available");
        assert_eq!(alpha["remaining_percent"], 50.0);
        assert_eq!(alpha["limiting_window"], "five_hour");
        assert_eq!(alpha["windows"][0]["known"], true);
        let text = capacity.to_string();
        assert!(!text.contains("private-one") && !text.contains("private-two"));
        assert_eq!(
            engine.capacity_at(Some("absent"), 10000.0).unwrap_err(),
            "unknown_model"
        );
        let narrowed = engine.capacity_at(Some("model-a"), 10000.0).unwrap();
        assert_eq!(narrowed["providers"].as_array().unwrap().len(), 2);
        // After validity expires, the same data is unknown rather than available.
        let expired = engine.capacity_at(None, 10901.0).unwrap();
        assert_eq!(expired["providers"][0]["models"][0]["status"], "unknown");
        assert_eq!(expired["providers"][0]["models"][0]["evidence"], "stale");
    }

    /// 2026-12-02 12:00:00 UTC, the pace fixtures' evaluation clock.
    const PACE_NOW: f64 = 1_796_212_800.0;

    /// Opens an engine with a Claude subscription and an OpenCode-style monthly account.
    fn pace_engine() -> (tempfile::TempDir, Arc<Engine>) {
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let config_path = root.path().join("config.toml");
        let claude = "[[sources]]\naccount = \"claude-acct\"\nprovider = \"claude\"\nauth_family = \"anthropic\"\ncredential = \"native:claude-code\"\nnative_directory = \"/synthetic\"\nowner_reserve = true\nmodels = [{ id = \"opus\" }, { id = \"sonnet\" }, { id = \"fable\" }]\n[sources.harness]\nid = \"claude-code\"\nbinary = \"/bin/true\"\n[sources.collector]\ncommand = \"/bin/true\"\nsource = \"fixture-source\"\n";
        let opencode = "[[sources]]\naccount = \"oc-acct\"\nprovider = \"opencode-go\"\nauth_family = \"openai\"\ncredential = \"native:codex\"\nnative_directory = \"/synthetic\"\npriority_multiplier = 3.0\nmodels = [{ id = \"kimi\" }]\n[sources.harness]\nid = \"codex\"\nbinary = \"/bin/true\"\n[sources.collector]\ncommand = \"/bin/true\"\nsource = \"fixture-source\"\n";
        std::fs::write(&config_path, [claude, opencode].concat()).unwrap();
        let engine = Engine::open(&root.path().join("home"), &config_path).unwrap();
        (root, engine)
    }

    /// Records collector windows `(pool, window, models, remaining, reset)` observed at `at`.
    fn pace_record<R: Copy + Into<Option<f64>>>(
        engine: &Engine,
        account: &str,
        windows: &[(&str, &str, &[&str], f64, R)],
        extra: Value,
        at: f64,
    ) {
        let account: AccountId = account.parse().unwrap();
        let models: BTreeSet<String> = windows
            .iter()
            .flat_map(|(_, _, models, _, _)| models.iter().map(|model| (*model).to_owned()))
            .collect();
        let scope = CollectorScope {
            runtime: "fixture".into(),
            source: "fixture-source".into(),
            models,
        };
        let mut raw = json!({"version":1,"windows":windows.iter().map(|(pool, window, models, remaining, reset)| json!({
            "pool":pool,"window":window,"models":models,"remaining_percent":remaining,
            "observed_at":at,"valid_until":at + 900.0,"reset_at":(*reset).into()})).collect::<Vec<_>>()});
        if let (Some(raw), Some(extra)) = (raw.as_object_mut(), extra.as_object()) {
            raw.extend(extra.clone());
        }
        let snapshot = normalize_collector_output(&account, &scope, &raw, at, 256, 256).unwrap();
        engine
            .store
            .lock()
            .unwrap()
            .record_snapshot("fixture", &snapshot, 1000, at)
            .unwrap();
    }

    /// Claude rows: shared 5h/7d plus a fable-scoped weekly cap.
    fn claude_windows(
        weekly: f64,
    ) -> Vec<(
        &'static str,
        &'static str,
        &'static [&'static str],
        f64,
        f64,
    )> {
        const ALL: &[&str] = &["opus", "sonnet", "fable"];
        vec![
            ("primary", "five_hour", ALL, 80.0, PACE_NOW + 3.0 * 3600.0),
            (
                "secondary",
                "seven_day",
                ALL,
                weekly,
                PACE_NOW + 9.0 * 3600.0,
            ),
            (
                "model:fable",
                "seven_day",
                &["fable"],
                50.0,
                PACE_NOW + 9.0 * 3600.0,
            ),
        ]
    }

    /// Finds the binding view of `model` in a pace snapshot.
    fn pace_binding_of<'a>(snapshot: &'a Value, model: &str) -> &'a Value {
        snapshot["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|account| account["bindings"].as_array().unwrap())
            .find(|binding| binding["model"] == model)
            .unwrap()
    }

    /// A weekly burst is visible in the recent rate, while both read paths
    /// project from the full observed cycle and still flag sustained burn.
    #[test]
    fn weekly_projection_uses_cycle_rate() {
        const HOUR: f64 = 3600.0;
        let reset = PACE_NOW + 82.0 * HOUR;
        for (latest, before_burst, runs_out) in [(67.0, 90.0, false), (40.0, 80.0, true)] {
            let (_root, engine) = pace_engine();
            for (hours_ago, balance) in [(86.0, 100.0), (5.0, before_burst), (0.0, latest)] {
                pace_record(
                    &engine,
                    "claude-acct",
                    &[("secondary", "seven_day", &["opus"], balance, reset)],
                    json!({}),
                    PACE_NOW - hours_ago * HOUR,
                );
            }
            let accounts = ["claude-acct".into()];
            let legacy = engine.snapshot_at(&accounts, None, PACE_NOW).unwrap();
            let legacy_window = &legacy["accounts"][0]["windows"][0];
            assert_eq!(
                legacy_window["evaluation"]["projected_percent"]
                    .as_f64()
                    .unwrap()
                    < 0.0,
                runs_out
            );
            let pace = engine.pace_snapshot_at(&accounts, None, PACE_NOW).unwrap();
            let window = &pace["accounts"][0]["windows"][0];
            assert_eq!(window["projection_status"], "reliable");
            assert_eq!(window["reason_code"] == "projected_runout", runs_out);
            assert_eq!(window["runout_at"].as_f64().unwrap() < reset, runs_out);
            assert_eq!(
                pace_binding_of(&pace, "opus")["pace_state"] == "conserve",
                runs_out
            );
            for evidence in [&legacy_window["forecast"], window] {
                assert_eq!(evidence["rate_basis"], "cycle");
                assert_eq!(evidence["rate_recent"]["span_seconds"], 5.0 * HOUR);
                assert_eq!(evidence["rate_cycle"]["span_seconds"], 86.0 * HOUR);
                assert_eq!(
                    evidence["burn_percent_per_hour"],
                    evidence["rate_cycle"]["percent_per_hour"]
                );
                assert!(
                    evidence["rate_recent"]["percent_per_hour"]
                        .as_f64()
                        .unwrap()
                        > 4.0
                );
            }
            assert_eq!(
                pace["capacity"]["providers"][0]["models"][0]["binding_window"]["rate_basis"],
                "cycle"
            );
        }
    }

    /// An idle 5h window and tight weekly headroom produce an eligible Claude
    /// ranking with at most one point of spendable quota in either weekly window.
    #[test]
    fn pace_reads_idle_and_cap_claude_windows() {
        let (_root, engine) = pace_engine();
        // Live naming: the lane carries the family, memberships carry native ids.
        const ALL: &[&str] = &["opus", "sonnet", "claude-fable-5-2"];
        let reset = Some(PACE_NOW + 3.0 * 3600.0);
        let windows = [
            ("primary", "five_hour", ALL, 100.0, None),
            ("secondary", "seven_day", ALL, 11.0, reset),
            (
                "model:fable",
                "seven_day",
                &["claude-fable-5-2"][..],
                33.0,
                reset,
            ),
        ];
        for at in [PACE_NOW - 7200.0, PACE_NOW] {
            pace_record(&engine, "claude-acct", &windows, json!({}), at);
        }
        let snapshot = engine
            .pace_snapshot_at(&["claude-acct".into()], None, PACE_NOW)
            .unwrap();
        let windows = snapshot["accounts"][0]["windows"].as_array().unwrap();
        let window = |lane| {
            windows
                .iter()
                .find(|window| window["lane"] == lane)
                .unwrap()
        };
        let idle = window("primary");
        assert_eq!(idle["pace_state"], "steady");
        assert_eq!(idle["reason_code"], "idle_window");
        assert_eq!(idle["reset_at"], Value::Null);
        assert_eq!(idle["time_share"], 1.0);
        assert_eq!(idle["even_remaining_percent"], 100.0);
        assert_eq!(idle["pace_ratio"], 1.0);
        assert_eq!(idle["surplus_pp"], 0.0);
        assert_eq!(idle["base_score"], 1.0);
        let shared = window("secondary");
        assert_eq!(shared["pace_state"], "conserve");
        assert_eq!(shared["remaining_percent"], 11.0);
        assert_eq!(shared["effective_remaining_percent"], 1.0);
        assert_eq!(shared["reserve_adjusted"], true);
        assert_eq!(shared["projected_left_pp"], 1.0);
        let fable = window("model:fable");
        assert_eq!(fable["pace_state"], "conserve");
        assert_eq!(fable["remaining_percent"], 33.0);
        assert_eq!(fable["effective_remaining_percent"], 1.0);
        assert_eq!(fable["projected_left_pp"], 1.0);
        assert_eq!(
            fable["capped_by"],
            json!({
                "lane": "secondary", "source": "fixture-source", "window": "seven_day"
            })
        );
        let capacity = engine.pace_capacity_at(None, PACE_NOW).unwrap();
        assert_eq!(capacity["providers"][0]["provider"], "claude");
        assert_eq!(capacity["providers"][0]["pace_state"], "conserve");
        assert_eq!(capacity["providers"][0]["eligibility"], "eligible");
    }

    /// Verifies window binding, reserve blocking and expiry, and credit isolation
    /// through stored observations.
    #[test]
    fn pace_reads_bind_windows_and_apply_the_claude_reserve() {
        let (_root, engine) = pace_engine();
        const KIMI: &[&str] = &["kimi"];
        let monthly = [
            ("primary", "five_hour", KIMI, 100.0, PACE_NOW + 5.0 * 3600.0),
            (
                "primary",
                "seven_day",
                KIMI,
                90.0,
                PACE_NOW + 100.0 * 3600.0,
            ),
            ("primary", "monthly", KIMI, 3.0, PACE_NOW + 504.0 * 3600.0),
        ];
        pace_record(&engine, "oc-acct", &monthly, json!({}), PACE_NOW);
        pace_record(
            &engine,
            "claude-acct",
            &claude_windows(13.0),
            json!({}),
            PACE_NOW,
        );
        let snapshot = engine.pace_snapshot_at(&[], None, PACE_NOW).unwrap();
        assert_eq!(snapshot["schema_version"], 1);
        assert_eq!(snapshot["pace_policy_version"], 1);
        assert_eq!(snapshot["priority_revision"], 0);
        let opus = pace_binding_of(&snapshot, "opus");
        assert_eq!(opus["pace_state"], "conserve");
        assert_eq!(opus["eligibility"], "eligible");
        assert_eq!(opus["effective_score"], 0.656);
        assert_eq!(opus["binding_window"]["lane"], "secondary");
        assert_eq!(opus["reserve"]["status"], "clear");
        // Scoped membership: the fable cap governs only fable.
        assert_eq!(opus["governing_windows"].as_array().unwrap().len(), 2);
        let fable = pace_binding_of(&snapshot, "fable");
        assert_eq!(fable["binding_window"]["lane"], "model:fable");
        assert_eq!(fable["governing_windows"].as_array().unwrap().len(), 3);
        assert_eq!(fable["reserve"]["status"], "clear");
        // A conserving monthly cap binds although 5h and 7d have room.
        let kimi = pace_binding_of(&snapshot, "kimi");
        assert_eq!(kimi["pace_state"], "conserve");
        assert_eq!(kimi["binding_window"]["window"], "monthly");
        assert_eq!(kimi["effective_score"], 0.511);
        // Quota-only order ignores the legacy 3x source weight.
        let capacity = engine.pace_capacity_at(None, PACE_NOW).unwrap();
        let order: Vec<_> = capacity["providers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|provider| (provider["provider"].clone(), provider["score"].clone()))
            .collect();
        assert_eq!(
            order,
            [
                (json!("claude"), json!(0.656)),
                (json!("opencode-go"), json!(0.511))
            ]
        );
        assert_eq!(capacity["providers"][0]["models"][0]["model"], "opus");
        let wire = capacity.to_string();
        assert!(!wire.contains("claude-acct") && !wire.contains("oc-acct"));
        assert!(!wire.contains("\"lane\""));
        assert_eq!(snapshot["capacity"]["providers"], capacity["providers"]);
        // The legacy reads keep their schema and omit pace fields.
        let legacy = engine.snapshot_at(&[], None, PACE_NOW).unwrap();
        assert_eq!(legacy["schema_version"], 2);
        assert!(!legacy.to_string().contains("pace_state"));
        let legacy_capacity = engine.capacity_at(None, PACE_NOW).unwrap();
        assert_eq!(legacy_capacity["schema_version"], 1);
        // The legacy read keeps the 3x weight: 3 * (1 + (2 * 0.03 - 1)).
        let legacy_kimi = &legacy_capacity["providers"][1]["models"][0];
        assert_eq!(legacy_kimi["model"], "kimi");
        assert!((legacy_kimi["best_priority"].as_f64().unwrap() - 0.18).abs() < 1e-9);

        // 9% one minute later: the raw balance blocks every Claude row.
        let later = PACE_NOW + 60.0;
        pace_record(
            &engine,
            "claude-acct",
            &claude_windows(9.0),
            json!({}),
            later,
        );
        let snapshot = engine.pace_snapshot_at(&[], None, later).unwrap();
        for model in ["opus", "sonnet", "fable"] {
            let binding = pace_binding_of(&snapshot, model);
            assert_eq!(binding["eligibility"], "blocked", "{model}");
            assert_eq!(binding["reason_code"], "owner_reserve", "{model}");
            assert_eq!(binding["effective_score"], Value::Null, "{model}");
        }
        let opus = pace_binding_of(&snapshot, "opus");
        assert_eq!(opus["pace_state"], "conserve");
        assert_eq!(opus["reserve"]["status"], "blocked");
        let capacity = engine.pace_capacity_at(None, later).unwrap();
        assert_eq!(capacity["providers"][0]["provider"], "opencode-go");
        assert_eq!(capacity["providers"][1]["eligibility"], "blocked");
        // Expired weekly evidence leaves the reserve unverified: no Claude recommendation.
        let expired = later + 901.0;
        let snapshot = engine.pace_snapshot_at(&[], None, expired).unwrap();
        let opus = pace_binding_of(&snapshot, "opus");
        assert_eq!(opus["pace_state"], "unknown");
        assert_eq!(opus["eligibility"], "blocked");
        assert_eq!(opus["reason_code"], "owner_reserve_unverified");
        assert_eq!(opus["evidence"], "stale");
        let kimi = pace_binding_of(&snapshot, "kimi");
        assert_eq!(kimi["eligibility"], "unverified");
        assert_eq!(kimi["reason_code"], "stale_observation");

        // Reset credits change the legacy order but never the pace order.
        let before = engine.pace_capacity_at(None, later).unwrap();
        let legacy_before = engine.capacity_at(None, later).unwrap();
        pace_record(
            &engine,
            "oc-acct",
            &monthly,
            json!({"reset_credits":{"known":true,"available_count":3,"credits":[]}}),
            PACE_NOW,
        );
        let after = engine.pace_capacity_at(None, later).unwrap();
        assert_eq!(before["providers"], after["providers"]);
        assert_ne!(
            legacy_before["providers"][0]["score"],
            engine.capacity_at(None, later).unwrap()["providers"][0]["score"]
        );
    }

    /// A latch blocks until its reset; afterwards only fresh evidence restores pace.
    #[test]
    fn pace_latch_reset_and_cycle_change() {
        let (_root, engine) = pace_engine();
        const KIMI: &[&str] = &["kimi"];
        let reset = PACE_NOW + 3.0 * 3600.0;
        pace_record(
            &engine,
            "oc-acct",
            &[("primary", "five_hour", KIMI, 0.0, reset)],
            json!({}),
            PACE_NOW,
        );
        let at = PACE_NOW + 1800.0;
        let snapshot = engine
            .pace_snapshot_at(&["oc-acct".into()], None, at)
            .unwrap();
        let kimi = pace_binding_of(&snapshot, "kimi");
        assert_eq!(kimi["pace_state"], "exhausted");
        assert_eq!(kimi["reason_code"], "exhaustion_latched");
        assert_eq!(kimi["eligibility"], "blocked");
        assert_eq!(kimi["valid_until"], reset);
        assert_eq!(snapshot["accounts"][0]["windows"][0]["latched"], true);
        // After the reset without a new observation the result is unknown, not usable.
        let after = engine
            .pace_snapshot_at(&["oc-acct".into()], None, reset + 1.0)
            .unwrap();
        let kimi = pace_binding_of(&after, "kimi");
        assert_eq!(kimi["pace_state"], "unknown");
        assert_eq!(kimi["eligibility"], "unverified");
        // A fresh observation of the new cycle ranks normally.
        let next = reset + 60.0;
        pace_record(
            &engine,
            "oc-acct",
            &[("primary", "five_hour", KIMI, 100.0, next + 5.0 * 3600.0)],
            json!({}),
            next,
        );
        let fresh = engine.pace_capacity_at(None, next).unwrap();
        let row = &fresh["providers"][0];
        assert_eq!(row["provider"], "opencode-go");
        assert_eq!(row["pace_state"], "steady");
        assert_eq!(row["eligibility"], "eligible");
        assert_eq!(row["models"][0]["binding_window"]["label"], "5h");
        assert!(fresh["reevaluate_at"].as_f64().unwrap() <= next + pace::REFRESH_CAP_SECONDS);
    }

    /// A 5h window with surplus never burns: it stays steady and so does its
    /// provider, whose steady binding follows the week, the larger window. A
    /// weekly burn is held behind a steady monthly window, which binds with 1.0
    /// while the snapshot names the held burn until the month burns too.
    #[test]
    fn pace_reads_hold_a_shorter_burn_behind_a_longer_steady_window() {
        let (_root, engine) = pace_engine();
        const ALL: &[&str] = &["opus", "sonnet", "fable"];
        // A full 5h window with 1h left has ratio 5 and surplus 80 pp, yet stays
        // steady; the week at 98% with 150h left is steady too.
        let steady = [
            (
                "primary",
                "five_hour",
                ALL,
                100.0,
                Some(PACE_NOW + 1.0 * 3600.0),
            ),
            (
                "secondary",
                "seven_day",
                ALL,
                98.0,
                Some(PACE_NOW + 150.0 * 3600.0),
            ),
        ];
        pace_record(&engine, "claude-acct", &steady, json!({}), PACE_NOW);
        let snapshot = engine
            .pace_snapshot_at(&["claude-acct".into()], None, PACE_NOW)
            .unwrap();
        let windows = snapshot["accounts"][0]["windows"].as_array().unwrap();
        let five = windows
            .iter()
            .find(|window| window["lane"] == "primary")
            .unwrap();
        assert_eq!(
            (five["pace_state"].clone(), five["reason_code"].clone()),
            (json!("steady"), json!("on_pace"))
        );
        assert!((five["surplus_pp"].as_f64().unwrap() - 80.0).abs() < 1e-6);
        let opus = pace_binding_of(&snapshot, "opus");
        assert_eq!(opus["pace_state"], "steady");
        assert_eq!(opus["reason_code"], "on_pace");
        assert_eq!(opus["base_score"], 1.0);
        assert_eq!(opus["effective_score"], 1.0);
        assert_eq!(opus["binding_window"]["window"], "seven_day");
        assert_eq!(opus["suppressed_burn_window"], Value::Null);
        let capacity = engine.pace_capacity_at(None, PACE_NOW).unwrap();
        assert_eq!(capacity["providers"][0]["provider"], "claude");
        assert_eq!(capacity["providers"][0]["score"], 1.0);
        assert_eq!(capacity["providers"][0]["pace_state"], "steady");
        assert_eq!(
            capacity["providers"][0]["models"][0]["binding_window"]["window"],
            "seven_day"
        );
        assert_eq!(
            capacity["providers"][0]["models"][0]["binding_window"]["label"],
            "7d"
        );

        // OpenCode Go: a full 7d window with 84h left burns; the month at 60%
        // with 360h left is steady and holds the weekly burn.
        const KIMI: &[&str] = &["kimi"];
        let held = [
            (
                "primary",
                "seven_day",
                KIMI,
                100.0,
                Some(PACE_NOW + 84.0 * 3600.0),
            ),
            (
                "primary",
                "monthly",
                KIMI,
                60.0,
                Some(PACE_NOW + 360.0 * 3600.0),
            ),
        ];
        pace_record(&engine, "oc-acct", &held, json!({}), PACE_NOW);
        let snapshot = engine
            .pace_snapshot_at(&["oc-acct".into()], None, PACE_NOW)
            .unwrap();
        let kimi = pace_binding_of(&snapshot, "kimi");
        assert_eq!(kimi["pace_state"], "steady");
        assert_eq!(kimi["reason_code"], "on_pace");
        assert_eq!(kimi["base_score"], 1.0);
        assert_eq!(kimi["effective_score"], 1.0);
        assert_eq!(kimi["binding_window"]["window"], "monthly");
        assert_eq!(
            kimi["suppressed_burn_window"],
            json!({"lane": "primary", "source": "fixture-source", "window": "seven_day"})
        );
        let capacity = engine.pace_capacity_at(None, PACE_NOW).unwrap();
        let opencode = capacity["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|provider| provider["provider"] == "opencode-go")
            .unwrap();
        assert_eq!(opencode["pace_state"], "steady");
        assert_eq!(opencode["score"], 1.0);
        assert_eq!(opencode["models"][0]["binding_window"]["window"], "monthly");
        // A burning month releases the weekly burn; the higher burn score, the
        // week's (1.5 over 1.45), binds.
        let released = [
            held[0],
            (
                "primary",
                "monthly",
                KIMI,
                95.0,
                Some(PACE_NOW + 360.0 * 3600.0),
            ),
        ];
        pace_record(&engine, "oc-acct", &released, json!({}), PACE_NOW);
        let snapshot = engine
            .pace_snapshot_at(&["oc-acct".into()], None, PACE_NOW)
            .unwrap();
        let kimi = pace_binding_of(&snapshot, "kimi");
        assert_eq!(kimi["pace_state"], "burn");
        assert_eq!(kimi["reason_code"], "surplus_before_reset");
        assert_eq!(kimi["base_score"], 1.5);
        assert_eq!(kimi["binding_window"]["window"], "seven_day");
        assert_eq!(kimi["suppressed_burn_window"], Value::Null);
    }

    const OWNER: u32 = 1000;

    /// Pace engine with an OpenCode Go weekly burn above a conserving Claude account.
    fn priority_engine(writers: &str) -> (tempfile::TempDir, Arc<Engine>) {
        let (root, engine) = pace_engine();
        if !writers.is_empty() {
            let path = root.path().join("config.toml");
            let mut text = std::fs::read_to_string(&path).unwrap();
            text.push_str(&format!("[priority]\nwriter_uids = {writers}\n"));
            std::fs::write(&path, text).unwrap();
        }
        const KIMI: &[&str] = &["kimi"];
        let weekly = [
            ("primary", "five_hour", KIMI, 100.0, None),
            (
                "primary",
                "seven_day",
                KIMI,
                90.0,
                Some(PACE_NOW + 100.0 * 3600.0),
            ),
        ];
        pace_record(&engine, "oc-acct", &weekly, json!({}), PACE_NOW);
        pace_record(
            &engine,
            "claude-acct",
            &claude_windows(13.0),
            json!({}),
            PACE_NOW,
        );
        (root, engine)
    }

    /// Opens an engine like `priority_engine("[1000]")` and, when `provider` is
    /// not empty, one more external Claude source with that provider name,
    /// `observe_only = true` and `owner_reserve = true`. Its subscription is
    /// nearly full, so it would outrank both normal accounts if agents saw it.
    fn observe_engine(provider: &str) -> (tempfile::TempDir, Arc<Engine>) {
        let (root, engine) = priority_engine("[1000]");
        if !provider.is_empty() {
            let path = root.path().join("config.toml");
            let mut text = std::fs::read_to_string(&path).unwrap();
            text.push_str(&format!(
                "[[sources]]\naccount = \"claude-owner-acct\"\nprovider = \"{provider}\"\nauth_family = \"anthropic\"\ncredential = \"native:claude-code\"\nnative_directory = \"/synthetic\"\nowner_reserve = true\nobserve_only = true\nexecution = \"external\"\nmodels = [{{ id = \"opus\" }}, {{ id = \"owner-only\" }}]\n[sources.harness]\nid = \"claude-code\"\nbinary = \"/bin/true\"\n[sources.collector]\ncommand = \"/bin/true\"\nsource = \"fixture-source\"\n"
            ));
            std::fs::write(&path, text).unwrap();
            engine.reload().unwrap();
        }
        (root, engine)
    }

    /// The observe-only source is listed for the owner and absent from every
    /// agent read; under a shared provider name the normal binding is unchanged.
    #[test]
    fn observe_only_source_is_listed_but_never_offered_to_agents() {
        assert_eq!(agent_coverage("partial", &[], &BTreeSet::new()), "partial");
        let only_hidden = vec![json!({"account":"owner-acct"})];
        let hidden = BTreeSet::from(["owner-acct"]);
        assert_eq!(
            agent_coverage("complete", &only_hidden, &hidden),
            "complete"
        );
        assert_eq!(agent_coverage("partial", &only_hidden, &hidden), "complete");
        assert_eq!(agent_coverage("unknown", &only_hidden, &hidden), "unknown");
        let normal = vec![
            json!({"account":"claude-acct"}),
            json!({"account":"owner-acct"}),
        ];
        assert_eq!(agent_coverage("partial", &normal, &hidden), "partial");

        let (_base_root, baseline) = observe_engine("");
        for provider in ["claude-owner", "claude"] {
            let (_root, engine) = observe_engine(provider);
            pace_record(
                &engine,
                "claude-owner-acct",
                &claude_windows(100.0),
                json!({}),
                PACE_NOW,
            );

            // The owner sees the account, flagged, in both snapshots.
            let legacy = engine.snapshot_at(&[], None, PACE_NOW).unwrap();
            let accounts = legacy["accounts"].as_array().unwrap();
            let owner = &accounts
                .iter()
                .find(|account| account["account"] == "claude-owner-acct")
                .unwrap();
            assert_eq!(owner["observe_only"], true, "{provider}");
            assert_eq!(owner["models"].as_array().unwrap().len(), 2);
            for account in accounts
                .iter()
                .filter(|account| account["account"] != "claude-owner-acct")
            {
                assert!(account.get("observe_only").is_none(), "{provider}");
            }
            let pace = engine.pace_snapshot_at(&[], None, PACE_NOW).unwrap();
            let paces = pace["accounts"].as_array().unwrap();
            assert_eq!(paces.len(), 3, "{provider}");
            let owner = &paces
                .iter()
                .find(|account| account["account"] == "claude-owner-acct")
                .unwrap();
            assert_eq!(owner["observe_only"], true, "{provider}");
            // No owner reserve: the full balance is the effective balance.
            let weekly = owner["windows"]
                .as_array()
                .unwrap()
                .iter()
                .find(|window| window["window"] == "seven_day" && window["lane"] == "secondary")
                .unwrap();
            assert_eq!(weekly["reserve_adjusted"], false, "{provider}");
            assert_eq!(weekly["effective_remaining_percent"], 100.0, "{provider}");
            let opus = owner["bindings"]
                .as_array()
                .unwrap()
                .iter()
                .find(|binding| binding["model"] == "opus")
                .unwrap();
            assert_eq!(opus["reserve"], Value::Null, "{provider}");
            assert_eq!(opus["eligibility"], "eligible", "{provider}");
            assert!(
                opus["effective_score"]
                    .as_f64()
                    .is_some_and(|score| score > 1.0),
                "{provider}"
            );

            // Agents get exactly the order of the configuration without it.
            let pace_capacity = engine.pace_capacity_at(None, PACE_NOW).unwrap();
            assert_eq!(
                pace_capacity["providers"],
                baseline.pace_capacity_at(None, PACE_NOW).unwrap()["providers"],
                "{provider}"
            );
            assert_eq!(
                pace["capacity"]["providers"], pace_capacity["providers"],
                "{provider}"
            );
            let capacity = engine.capacity_at(None, PACE_NOW).unwrap();
            assert_eq!(
                capacity["providers"],
                baseline.capacity_at(None, PACE_NOW).unwrap()["providers"],
                "{provider}"
            );
            for wire in [pace_capacity.to_string(), capacity.to_string()] {
                assert!(
                    !wire.contains("owner") && !wire.contains("claude-owner-acct"),
                    "{provider}"
                );
            }
            assert_eq!(
                engine.capacity_at(Some("owner-only"), PACE_NOW),
                Err("unknown_model")
            );
            assert_eq!(
                engine.pace_capacity_at(Some("owner-only"), PACE_NOW),
                Err("unknown_model")
            );
            // The hook text is byte-identical to the one of the baseline.
            let limit = crate::capacity::HOOK_DEFAULT_CHARS;
            assert_eq!(
                crate::pace_view::hook_block(pace_capacity.clone(), limit)
                    .unwrap()
                    .unwrap()
                    .text,
                crate::pace_view::hook_block(
                    baseline.pace_capacity_at(None, PACE_NOW).unwrap(),
                    limit
                )
                .unwrap()
                .unwrap()
                .text,
                "{provider}"
            );
            assert_eq!(
                crate::capacity::hook_block(capacity.clone(), limit)
                    .unwrap()
                    .text,
                crate::capacity::hook_block(baseline.capacity_at(None, PACE_NOW).unwrap(), limit)
                    .unwrap()
                    .text,
                "{provider}"
            );

            // Priority targets never include an observe-only-only provider.
            let list = engine.priority_list_at(Some(OWNER), PACE_NOW).unwrap();
            let listed: Vec<&str> = list["providers"]
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| entry["provider"].as_str().unwrap())
                .collect();
            assert_eq!(listed, ["claude", "opencode-go"], "{provider}");
            assert_eq!(
                engine.priority_change_at(
                    change("claude-owner", Some((Some(2.0), None, "day")), 0, ID1),
                    Some(OWNER),
                    PACE_NOW
                ),
                Err("unknown_provider"),
                "{provider}"
            );
        }
    }

    /// Builds a priority write as the IPC layer would.
    fn change(
        provider: &str,
        set: Option<(Option<f64>, Option<bool>, &str)>,
        expected: u64,
        id: &str,
    ) -> priority::Change {
        let mut request = crate::ipc::Request {
            version: 1,
            method: if set.is_some() {
                "priority_set"
            } else {
                "priority_clear"
            }
            .into(),
            provider: Some(provider.into()),
            expected_revision: Some(expected),
            request_id: Some(id.into()),
            ..Default::default()
        };
        if let Some((multiplier, excluded, expiry)) = set {
            request.multiplier = multiplier;
            request.excluded = excluded;
            request.expiry = Some(expiry.into());
        }
        priority_change(&request).unwrap()
    }

    /// Provider order of a pace capacity result.
    fn order(capacity: &Value) -> Vec<&str> {
        capacity["providers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|provider| provider["provider"].as_str().unwrap())
            .collect()
    }

    const ID1: &str = "11111111-1111-4111-8111-111111111111";
    const ID2: &str = "22222222-2222-4222-8222-222222222222";
    const ID3: &str = "33333333-3333-4333-8333-333333333333";
    const ID4: &str = "44444444-4444-4444-8444-444444444444";

    /// Writes are refused without a configured writer and for unlisted peers.
    #[test]
    fn priority_writes_require_a_listed_writer() {
        let (_root, engine) = priority_engine("");
        let set = || change("claude", Some((Some(2.0), None, "day")), 0, ID1);
        assert_eq!(
            engine.priority_change_at(set(), Some(OWNER), PACE_NOW),
            Err("priority_writes_disabled")
        );
        let (_root, engine) = priority_engine("[1000]");
        for peer in [None, Some(OWNER + 1)] {
            assert_eq!(
                engine.priority_change_at(set(), peer, PACE_NOW),
                Err("unauthorized")
            );
        }
        let list = engine.priority_list_at(Some(OWNER + 1), PACE_NOW).unwrap();
        assert_eq!(list["priority_revision"], 0);
        assert_eq!(list["writes_enabled"], true);
        assert_eq!(list["can_write"], false);
        assert_eq!(list["rules"], json!([]));
        assert_eq!(
            engine.priority_list_at(Some(OWNER), PACE_NOW).unwrap()["can_write"],
            true
        );
        assert_eq!(
            engine.priority_change_at(
                change("glm", Some((Some(2.0), None, "day")), 0, ID1),
                Some(OWNER),
                PACE_NOW
            ),
            Err("unknown_provider")
        );
        // Neither request was recorded.
        assert_eq!(
            engine.priority_audit_at(None, None, PACE_NOW).unwrap()["entries"],
            json!([])
        );
    }

    /// A factor reorders providers, an exclusion blocks one, both expire at
    /// evaluation time, and the hook line shows them.
    #[test]
    fn priority_rules_reorder_exclude_and_expire() {
        let (_root, engine) = priority_engine("[1000]");
        let before = engine.pace_capacity_at(None, PACE_NOW).unwrap();
        assert_eq!(order(&before), ["opencode-go", "claude"]);
        assert_eq!(before["priority_revision"], 0);

        let applied = engine
            .priority_change_at(
                change("claude", Some((Some(3.0), None, "day")), 0, ID1),
                Some(OWNER),
                PACE_NOW,
            )
            .unwrap();
        assert_eq!(applied["status"], "applied");
        assert_eq!(applied["priority_revision"], 1);
        assert_eq!(applied["previous"], Value::Null);
        assert_eq!(applied["rule"]["expires_at"], PACE_NOW + 86_400.0);
        assert_eq!(applied["rule"]["set_by_uid"], OWNER);
        let boosted = engine.pace_capacity_at(None, PACE_NOW).unwrap();
        assert_eq!(order(&boosted), ["claude", "opencode-go"]);
        assert_eq!(boosted["priority_revision"], 1);
        let opus = &boosted["providers"][0]["models"][0];
        assert_eq!(opus["effective_multiplier"], 3.0);
        assert_eq!(opus["effective_score"], 1.967);
        assert_eq!(opus["priority_expires_at"], PACE_NOW + 86_400.0);

        let reset = PACE_NOW + 100.0 * 3600.0;
        let list = engine.priority_list_at(Some(OWNER), PACE_NOW).unwrap();
        assert_eq!(
            list["providers"],
            json!([{"provider":"claude","until_reset_at":PACE_NOW + 9.0 * 3600.0,
                    "models":["opus","sonnet","fable"]},
                {"provider":"opencode-go","until_reset_at":reset,"models":["kimi"]}])
        );
        let excluded = engine
            .priority_change_at(
                change(
                    "opencode-go",
                    Some((None, Some(true), "until_reset")),
                    1,
                    ID2,
                ),
                Some(OWNER),
                PACE_NOW,
            )
            .unwrap();
        assert_eq!(excluded["rule"]["expires_at"], reset);
        assert_eq!(excluded["rule"]["multiplier"], Value::Null);
        let capacity = engine.pace_capacity_at(None, PACE_NOW).unwrap();
        assert_eq!(order(&capacity), ["claude", "opencode-go"]);
        let kimi = &capacity["providers"][1];
        assert_eq!(kimi["eligibility"], "blocked");
        assert_eq!(kimi["score"], Value::Null);
        assert_eq!(kimi["models"][0]["reason_code"], "owner_excluded");
        assert_eq!(kimi["models"][0]["priority_expires_at"], reset);
        // The binding decisions of the pace snapshot carry the same rule.
        let snapshot = engine.pace_snapshot_at(&[], None, PACE_NOW).unwrap();
        assert_eq!(snapshot["priority_revision"], 2);
        assert_eq!(pace_binding_of(&snapshot, "kimi")["eligibility"], "blocked");
        assert_eq!(
            pace_binding_of(&snapshot, "sonnet")["effective_multiplier"],
            3.0
        );
        let hook = pace_view::hook_block(capacity, 2500).unwrap().unwrap();
        assert!(
            hook.text
                .contains("claude · opus/sonnet 1.967 ×3 owner conserve 7d"),
            "{}",
            hook.text
        );
        assert!(
            hook.text
                .contains("opencode-go · excluded by owner burn 7d")
        );
        let unruled_hook = pace_view::hook_block(before, 2500).unwrap().unwrap();
        assert_ne!(hook.digest, unruled_hook.digest);

        // `forever` has no expiry; the day rule expires a day later.
        engine
            .priority_change_at(
                change("opencode-go", Some((Some(0.5), None, "forever")), 2, ID3),
                Some(OWNER),
                PACE_NOW,
            )
            .unwrap();
        let later = PACE_NOW + 86_400.0;
        let list = engine.priority_list_at(Some(OWNER), later).unwrap();
        let status: Vec<(&str, &str)> = list["rules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|rule| {
                (
                    rule["provider"].as_str().unwrap(),
                    rule["status"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(status, [("claude", "expired"), ("opencode-go", "active")]);
        assert_eq!(list["rules"][1]["expires_at"], Value::Null);
        let expired = engine.pace_capacity_at(None, later).unwrap();
        let claude = expired["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|provider| provider["provider"] == "claude")
            .unwrap();
        assert_eq!(claude["models"][0]["effective_multiplier"], 1.0);
        assert_eq!(claude["models"][0]["priority_expires_at"], Value::Null);
        let audit = engine.priority_audit_at(None, None, later).unwrap();
        let expired: Vec<bool> = audit["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["expired"].as_bool().unwrap())
            .collect();
        assert_eq!(expired, [false, false, true]);
        // Stale evidence gives no reset to capture.
        assert_eq!(
            engine.priority_change_at(
                change("claude", Some((Some(2.0), None, "until_reset")), 3, ID4),
                Some(OWNER),
                later,
            ),
            Err("reset_unavailable")
        );
    }

    /// A priority rule with `until_reset` on a steady 5h and 7d binding captures
    /// the weekly reset: the larger steady window decides the binding, although
    /// the 5h window resets first.
    #[test]
    fn priority_until_reset_on_a_steady_short_and_weekly_binding_takes_the_week() {
        let (root, engine) = pace_engine();
        let path = root.path().join("config.toml");
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str("[priority]\nwriter_uids = [1000]\n");
        std::fs::write(&path, text).unwrap();
        // A full 5h window with 1h left stays steady beside a steady week at 98%
        // with 150h left.
        const ALL: &[&str] = &["opus", "sonnet", "fable"];
        let week = PACE_NOW + 150.0 * 3600.0;
        let steady = [
            (
                "primary",
                "five_hour",
                ALL,
                100.0,
                Some(PACE_NOW + 1.0 * 3600.0),
            ),
            ("secondary", "seven_day", ALL, 98.0, Some(week)),
        ];
        pace_record(&engine, "claude-acct", &steady, json!({}), PACE_NOW);
        let snapshot = engine
            .pace_snapshot_at(&["claude-acct".into()], None, PACE_NOW)
            .unwrap();
        assert_eq!(
            pace_binding_of(&snapshot, "opus")["binding_window"]["window"],
            "seven_day"
        );
        // The listed deadline is the weekly reset, not the 5h reset an hour away.
        let list = engine.priority_list_at(Some(OWNER), PACE_NOW).unwrap();
        let claude = list["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|provider| provider["provider"] == "claude")
            .unwrap();
        assert_eq!(claude["until_reset_at"], week);
        let applied = engine
            .priority_change_at(
                change("claude", Some((Some(2.0), None, "until_reset")), 0, ID1),
                Some(OWNER),
                PACE_NOW,
            )
            .unwrap();
        assert_eq!(applied["rule"]["expires_at"], week);
        // Two hours later the 5h window is in a new cycle and the week is the
        // same: the rule is still active and ends with the week.
        let later = PACE_NOW + 2.0 * 3600.0;
        let next = [
            (
                "primary",
                "five_hour",
                ALL,
                100.0,
                Some(later + 4.0 * 3600.0),
            ),
            ("secondary", "seven_day", ALL, 98.0, Some(week)),
        ];
        pace_record(&engine, "claude-acct", &next, json!({}), later);
        let capacity = engine.pace_capacity_at(None, later).unwrap();
        assert_eq!(capacity["providers"][0]["provider"], "claude");
        let opus = &capacity["providers"][0]["models"][0];
        assert_eq!(opus["effective_multiplier"], 2.0);
        assert_eq!(opus["effective_score"], 2.0);
        assert_eq!(opus["priority_expires_at"], week);
    }

    /// Compare-and-set, idempotent replay, clear and the paginated audit.
    #[test]
    fn priority_writes_are_compare_and_set_idempotent_and_audited() {
        let (_root, engine) = priority_engine("[1000, 1001]");
        let set = change("claude", Some((Some(2.0), None, "forever")), 0, ID1);
        let first = engine
            .priority_change_at(set.clone(), Some(OWNER), PACE_NOW)
            .unwrap();
        // A stale revision is refused with the current one and is not recorded.
        let stale = engine
            .priority_change_at(
                change("claude", Some((Some(1.5), None, "day")), 0, ID2),
                Some(OWNER),
                PACE_NOW,
            )
            .unwrap();
        assert_eq!(stale["status"], "conflict");
        assert_eq!(stale["priority_revision"], 1);
        assert_eq!(stale["expected_revision"], 0);
        assert_eq!(stale["rule"], first["rule"]);
        // The same id, actor and payload replays the original result, even when stale.
        let replay = engine
            .priority_change_at(set.clone(), Some(OWNER), PACE_NOW + 10.0)
            .unwrap();
        let mut expected = first.clone();
        expected["replayed"] = json!(true);
        assert_eq!(replay, expected);
        // Another payload or actor for the id conflicts.
        assert_eq!(
            engine.priority_change_at(
                change("claude", Some((Some(2.5), None, "forever")), 0, ID1),
                Some(OWNER),
                PACE_NOW
            ),
            Err("request_conflict")
        );
        assert_eq!(
            engine.priority_change_at(set, Some(OWNER + 1), PACE_NOW),
            Err("request_conflict")
        );
        let cleared = engine
            .priority_change_at(change("claude", None, 1, ID2), Some(OWNER + 1), PACE_NOW)
            .unwrap();
        assert_eq!(cleared["status"], "applied");
        assert_eq!(cleared["priority_revision"], 2);
        assert_eq!(cleared["rule"], Value::Null);
        assert_eq!(cleared["previous"], first["rule"]);
        let capacity = engine.pace_capacity_at(None, PACE_NOW).unwrap();
        assert_eq!(capacity["priority_revision"], 2);
        assert_eq!(order(&capacity), ["opencode-go", "claude"]);
        engine
            .priority_change_at(
                change("opencode-go", Some((Some(1.5), None, "day")), 2, ID3),
                Some(OWNER),
                PACE_NOW + 20.0,
            )
            .unwrap();

        let page = engine.priority_audit_at(Some(2), None, PACE_NOW).unwrap();
        assert_eq!(page["priority_revision"], 3);
        let entries = page["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["revision"], 3);
        assert_eq!(entries[0]["action"], "set");
        assert_eq!(entries[0]["provider"], "opencode-go");
        assert_eq!(entries[0]["at"], PACE_NOW + 20.0);
        assert_eq!(entries[0]["new"]["reason"], Value::Null);
        assert_eq!(entries[1]["action"], "clear");
        assert_eq!(entries[1]["actor_uid"], OWNER + 1);
        assert_eq!(entries[1]["old"]["multiplier"], 2.0);
        assert_eq!(entries[1]["new"], Value::Null);
        assert_eq!(entries[1]["request_id"], ID2);
        let before = page["next_before"].as_i64().unwrap();
        let rest = engine
            .priority_audit_at(Some(2), Some(before), PACE_NOW)
            .unwrap();
        let entries = rest["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["revision"], 1);
        assert_eq!(entries[0]["actor_uid"], OWNER);
        assert_eq!(rest["next_before"], Value::Null);
        assert_eq!(
            engine.priority_audit_at(Some(201), None, PACE_NOW),
            Err("invalid_request")
        );
    }

    /// Builds a plan write as the IPC layer would.
    fn plan_write(
        account: &str,
        set: Option<(f64, &str, Option<&str>)>,
        expected: u64,
        id: &str,
    ) -> setting::Change<plan::SetPlan> {
        plan_change(&plan_request(account, set, expected, id)).unwrap()
    }

    /// The `plan_set` or `plan_clear` request behind a plan write.
    fn plan_request(
        account: &str,
        set: Option<(f64, &str, Option<&str>)>,
        expected: u64,
        id: &str,
    ) -> crate::ipc::Request {
        let mut request = crate::ipc::Request {
            version: 1,
            method: if set.is_some() {
                "plan_set"
            } else {
                "plan_clear"
            }
            .into(),
            account: Some(account.into()),
            expected_revision: Some(expected),
            request_id: Some(id.into()),
            ..Default::default()
        };
        if let Some((price, period, note)) = set {
            request.price_usd = Some(price);
            request.period = Some(period.into());
            request.note = note.map(str::to_owned);
        }
        request
    }

    /// Plan writes share the priority writers and need a configured account.
    #[test]
    fn plan_writes_require_a_listed_writer_and_a_configured_account() {
        let set = || plan_write("claude-acct", Some((20.0, "month", None)), 0, ID1);
        let (_root, engine) = priority_engine("");
        assert_eq!(
            engine.setting_change_at(set(), Some(OWNER), PACE_NOW),
            Err("priority_writes_disabled")
        );
        let (_root, engine) = priority_engine("[1000]");
        for peer in [None, Some(OWNER + 1)] {
            assert_eq!(
                engine.setting_change_at(set(), peer, PACE_NOW),
                Err("unauthorized")
            );
        }
        let list = engine.plan_list(Some(OWNER + 1)).unwrap();
        assert_eq!(list["plan_revision"], 0);
        assert_eq!(list["writes_enabled"], true);
        assert_eq!(list["can_write"], false);
        assert_eq!(list["plans"], json!([]));
        let accounts = list["accounts"].as_array().unwrap();
        assert!(accounts.len() >= 2);
        assert!(accounts.iter().all(|entry| entry["plan"] == Value::Null));
        assert_eq!(
            engine.plan_list(Some(OWNER)).unwrap()["can_write"],
            json!(true)
        );
        // Priority writers alone do not make an unconfigured account a plan target.
        for set in [Some((20.0, "month", None)), None] {
            assert_eq!(
                engine.setting_change_at(
                    plan_write("missing-acct", set, 0, ID1),
                    Some(OWNER),
                    PACE_NOW
                ),
                Err("unknown_account")
            );
        }
        // A price without two decimals or an unknown period is malformed.
        for set in [(19.999, "month", None), (20.0, "year", None)] {
            assert_eq!(
                plan_change(&plan_request("claude-acct", Some(set), 0, ID1)),
                Err("invalid_request")
            );
        }
        assert_eq!(list["plan_revision"], 0);
    }

    /// An engine with one external Claude source named by a title and a login hint.
    fn external_claude_engine(extra: &str) -> (tempfile::TempDir, Arc<Engine>) {
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let config_path = root.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!("[[sources]]\naccount = \"claude-acct\"\nprovider = \"claude\"\nauth_family = \"anthropic\"\ncredential = \"native:claude-code\"\nnative_directory = \"/synthetic\"\nexecution = \"external\"\ntitle = \"Claude Max (work)\"\n{extra}models = [{{ id = \"opus\" }}]\n[sources.harness]\nid = \"claude-code\"\nbinary = \"/bin/true\"\n[sources.collector]\ncommand = \"/bin/true\"\nsource = \"fixture-source\"\n"),
        )
        .unwrap();
        let engine = Engine::open(&root.path().join("home"), &config_path).unwrap();
        (root, engine)
    }

    /// Reports one failed probe through the owner-only ingest path.
    fn report_failure(engine: &Engine, code: &str) -> Result<Value, &'static str> {
        engine.ingest(crate::delegated::failure_envelope(
            "claude-acct",
            "claude",
            "fixture-source",
            code,
        ))
    }

    /// A logged-out probe is stored per source with its start, published in the legacy and pace
    /// snapshots, the pace order, the hook line and the status; a later collection clears it.
    #[test]
    fn logged_out_probe_failure_is_published_everywhere_and_cleared_by_a_success() {
        let (_root, engine) = external_claude_engine("login_hint = \"run /login\"\n");
        // Without a failure nothing is published and the hook keeps its unknown wording.
        let read = engine.snapshot_at(&[], None, PACE_NOW).unwrap();
        assert!(read["accounts"][0].get("probe_failures").is_none());
        let before = engine.pace_capacity_at(None, PACE_NOW).unwrap();
        assert!(before["providers"][0].get("probe_failures").is_none());
        let revision = before["revision"].as_i64().unwrap();
        assert_eq!(engine.status().unwrap()["probe_failures"], json!([]));

        // Unknown codes, other bindings and loose fields are refused and store nothing.
        for envelope in [
            crate::delegated::failure_envelope(
                "claude-acct",
                "claude",
                "fixture-source",
                "SYNTHETIC_SECRET_CANARY",
            ),
            crate::delegated::failure_envelope(
                "claude-acct",
                "claude",
                "other-source",
                "credential_logged_out",
            ),
            crate::delegated::failure_envelope(
                "other-acct",
                "claude",
                "fixture-source",
                "credential_logged_out",
            ),
            json!({"version":1,"account":"claude-acct","provider":"claude","source":"fixture-source","failure":{"code":"credential_logged_out","detail":"x"}}),
        ] {
            assert_eq!(engine.ingest(envelope), Err("invalid_observation"));
        }
        assert_eq!(engine.status().unwrap()["probe_failures"], json!([]));

        // The service stamps `since`; a repeat keeps it and another code restarts it.
        let account: AccountId = "claude-acct".parse().unwrap();
        let stored = |engine: &Engine| engine.store.lock().unwrap().probe_failures().unwrap();
        assert_eq!(
            report_failure(&engine, "credential_logged_out").unwrap()["failure"],
            true
        );
        let first = stored(&engine);
        assert_eq!(first.len(), 1);
        assert_eq!(
            (first[0].code.as_str(), first[0].source.as_str()),
            ("credential_logged_out", "fixture-source")
        );
        report_failure(&engine, "credential_logged_out").unwrap();
        let repeat = stored(&engine);
        assert_eq!(repeat[0].since, first[0].since);
        assert!(repeat[0].updated_at >= first[0].updated_at);
        report_failure(&engine, "credential_unavailable").unwrap();
        assert_eq!(stored(&engine)[0].code, "credential_unavailable");
        // Pin the start so the rendering is deterministic.
        {
            let mut store = engine.store.lock().unwrap();
            store
                .clear_probe_failure(&account, "fixture-source")
                .unwrap();
            assert!(
                store
                    .record_probe_failure(
                        &account,
                        "fixture-source",
                        "credential_logged_out",
                        PACE_NOW - 3600.0
                    )
                    .unwrap()
            );
            // The same code again is not a change.
            assert!(
                !store
                    .record_probe_failure(
                        &account,
                        "fixture-source",
                        "credential_logged_out",
                        PACE_NOW - 10.0
                    )
                    .unwrap()
            );
        }
        let expected = json!({"source":"fixture-source","code":"credential_logged_out",
            "since":PACE_NOW - 3600.0,"updated_at":PACE_NOW - 3600.0,"login_hint":"run /login"});
        let expected = {
            let mut value = expected;
            value["updated_at"] = json!(PACE_NOW - 10.0);
            value
        };
        let legacy = engine.snapshot_at(&[], None, PACE_NOW).unwrap();
        assert_eq!(legacy["accounts"][0]["probe_failures"], json!([expected]));
        let pace = engine.pace_snapshot_at(&[], None, PACE_NOW).unwrap();
        assert_eq!(pace["accounts"][0]["probe_failures"], json!([expected]));
        assert!(pace["accounts"][0]["identity"]["title"] == "Claude Max (work)");
        let order = engine.pace_capacity_at(None, PACE_NOW).unwrap();
        assert!(order["revision"].as_i64().unwrap() > revision);
        assert_eq!(
            order["providers"][0]["probe_failures"],
            json!([{"code":"credential_logged_out","since":PACE_NOW - 3600.0,
                "login_hint":"run /login","account_title":"Claude Max (work)"}])
        );
        assert_eq!(pace["capacity"]["providers"], order["providers"]);
        let hook = crate::pace_view::hook_block(order, 2500).unwrap().unwrap();
        assert!(
            hook.text.lines().any(|line| line
                == "claude · LOGGED OUT since 11:00 — run /login for account Claude Max (work)"),
            "{}",
            hook.text
        );
        assert!(
            hook.text
                .lines()
                .filter(|line| line.starts_with("claude"))
                .all(|line| !line.contains("unknown") && !line.contains("stale")),
            "{}",
            hook.text
        );
        // Agent-facing legacy capacity carries no failure and no account text.
        let wire = engine.capacity_at(None, PACE_NOW).unwrap().to_string();
        assert!(
            !wire.contains("LOGGED")
                && !wire.contains("logged_out")
                && !wire.contains("Claude Max")
        );

        let status = engine.status().unwrap();
        let failures = status["probe_failures"].as_array().unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0]["account"], "claude-acct");
        assert_eq!(failures[0]["provider"], "claude");
        assert_eq!(failures[0]["source"], "fixture-source");
        assert_eq!(failures[0]["code"], "credential_logged_out");
        assert_eq!(failures[0]["since"], PACE_NOW - 3600.0);
        assert_eq!(failures[0]["login_hint"], "run /login");

        // A collected observation ends the failure and advances the revision.
        let now = now();
        let revision = engine.settings.lock().unwrap().revision.clone();
        let observation = json!({"version":1,"windows":[{"pool":"primary","window":"five_hour",
            "models":["opus"],"remaining_percent":80,"observed_at":now,"valid_until":now + 900.0,
            "reset_at":now + 10_000.0}]});
        let stored_at = engine
            .ingest(
                json!({"version":1,"config_revision":revision,"account":"claude-acct",
                "provider":"claude","source":"fixture-source","observation":observation}),
            )
            .unwrap();
        assert_eq!(stored_at["stored"], true);
        assert!(stored(&engine).is_empty());
        let after = engine.pace_capacity_at(None, now).unwrap();
        assert_eq!(after["revision"], stored_at["revision"]);
        assert!(after["providers"][0].get("probe_failures").is_none());
        assert!(
            engine.snapshot_at(&[], None, now).unwrap()["accounts"][0]
                .get("probe_failures")
                .is_none()
        );
    }

    /// Without a `login_hint` the generic wording applies, other failures are labeled by code,
    /// and a failure of a source that is no longer configured is not published.
    #[test]
    fn probe_failure_wording_defaults_and_unconfigured_sources() {
        let (_root, engine) = external_claude_engine("");
        let account: AccountId = "claude-acct".parse().unwrap();
        {
            let mut store = engine.store.lock().unwrap();
            store
                .record_probe_failure(
                    &account,
                    "fixture-source",
                    "credential_logged_out",
                    PACE_NOW - 7200.0,
                )
                .unwrap();
            store
                .record_probe_failure(
                    &account,
                    "removed-source",
                    "credential_logged_out",
                    PACE_NOW - 7200.0,
                )
                .unwrap();
        }
        let read = engine.snapshot_at(&[], None, PACE_NOW).unwrap();
        let failures = read["accounts"][0]["probe_failures"].as_array().unwrap();
        assert_eq!(failures.len(), 1);
        assert!(failures[0].get("login_hint").is_none());
        assert_eq!(
            engine.status().unwrap()["probe_failures"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let hook = |engine: &Engine| {
            crate::pace_view::hook_block(engine.pace_capacity_at(None, PACE_NOW).unwrap(), 2500)
                .unwrap()
                .unwrap()
                .text
        };
        assert!(
            hook(&engine).lines().any(|line| line
                == "claude · LOGGED OUT since 10:00 — log in again for account Claude Max (work)"),
            "{}",
            hook(&engine)
        );
        let digest = |engine: &Engine| {
            crate::pace_view::hook_block(engine.pace_capacity_at(None, PACE_NOW).unwrap(), 2500)
                .unwrap()
                .unwrap()
                .digest
        };
        let logged_out = digest(&engine);
        engine
            .store
            .lock()
            .unwrap()
            .record_probe_failure(
                &account,
                "fixture-source",
                "credential_expired",
                PACE_NOW - 600.0,
            )
            .unwrap();
        assert!(
            hook(&engine)
                .lines()
                .any(|line| line == "claude · probe failing since 11:50: credential_expired"),
            "{}",
            hook(&engine)
        );
        // A changed failure re-delivers the hook block.
        assert_ne!(digest(&engine), logged_out);
        engine
            .store
            .lock()
            .unwrap()
            .clear_probe_failure(&account, "fixture-source")
            .unwrap();
        assert!(!hook(&engine).contains("failing") && !hook(&engine).contains("LOGGED"));
    }

    /// The observed identity and the owner-set title are published on both snapshots,
    /// a title alone still names an account, and agent reads never carry either.
    #[test]
    fn identity_and_title_are_published_on_both_snapshots_only() {
        let (root, engine) = priority_engine("[1000]");
        let path = root.path().join("config.toml");
        let text = std::fs::read_to_string(&path).unwrap().replace(
            "[[sources]]\naccount = \"oc-acct\"",
            "[[sources]]\naccount = \"oc-acct\"\ntitle = \"Fake Go Plan\"",
        );
        std::fs::write(&path, text).unwrap();
        engine.reload().unwrap();
        let find = |read: &Value, name: &str| {
            read["accounts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|account| account["account"] == name)
                .cloned()
                .unwrap()
        };
        // Only the title is known for the OpenCode account; nothing for Claude yet.
        for read in [
            engine.snapshot_at(&[], None, PACE_NOW).unwrap(),
            engine.pace_snapshot_at(&[], None, PACE_NOW).unwrap(),
        ] {
            assert_eq!(
                find(&read, "oc-acct")["identity"],
                json!({"title":"Fake Go Plan"})
            );
            assert!(find(&read, "claude-acct").get("identity").is_none());
        }
        let observed = json!({"email":"fake@example.test","organization":"Fake Org",
            "plan":"Team · Max 5x","source":"claude-config"});
        pace_record(
            &engine,
            "claude-acct",
            &claude_windows(13.0),
            json!({"identity":observed}),
            PACE_NOW,
        );
        for read in [
            engine.snapshot_at(&[], None, PACE_NOW).unwrap(),
            engine.pace_snapshot_at(&[], None, PACE_NOW).unwrap(),
        ] {
            assert_eq!(find(&read, "claude-acct")["identity"], observed);
        }
        // An absent field keeps the last observation; an explicit null clears it.
        pace_record(
            &engine,
            "claude-acct",
            &claude_windows(13.0),
            json!({}),
            PACE_NOW + 10.0,
        );
        let read = engine.snapshot_at(&[], None, PACE_NOW + 10.0).unwrap();
        assert_eq!(find(&read, "claude-acct")["identity"], observed);
        pace_record(
            &engine,
            "claude-acct",
            &claude_windows(13.0),
            json!({"identity":null}),
            PACE_NOW + 20.0,
        );
        let read = engine.snapshot_at(&[], None, PACE_NOW + 20.0).unwrap();
        assert!(find(&read, "claude-acct").get("identity").is_none());
        pace_record(
            &engine,
            "claude-acct",
            &claude_windows(13.0),
            json!({"identity":observed}),
            PACE_NOW + 30.0,
        );
        for read in [
            engine.capacity_at(None, PACE_NOW + 30.0).unwrap(),
            engine.pace_capacity_at(None, PACE_NOW + 30.0).unwrap(),
        ] {
            let text = read.to_string();
            assert!(!text.contains("fake@example.test") && !text.contains("Fake Go Plan"));
        }
    }

    /// Compare-and-set, idempotent replay, clear, the paginated audit and the
    /// exposure on both snapshots.
    #[test]
    fn plan_writes_are_compare_and_set_idempotent_audited_and_published() {
        let (_root, engine) = priority_engine("[1000, 1001]");
        let set = plan_write("claude-acct", Some((20.0, "month", Some(" Max "))), 0, ID1);
        let first = engine
            .setting_change_at(set.clone(), Some(OWNER), PACE_NOW)
            .unwrap();
        assert_eq!(first["status"], "applied");
        assert_eq!(first["audit_id"], 1);
        assert_eq!(first["previous"], Value::Null);
        let stored = json!({"account":"claude-acct","price_usd":20.0,"period":"month",
            "note":"Max","set_at":PACE_NOW,"set_by_uid":OWNER,"revision":1});
        assert_eq!(first["plan"], stored);
        let exposed = json!({"price_usd":20.0,"period":"month","set_at":PACE_NOW,"revision":1});
        let account = |read: &Value, name: &str| {
            read["accounts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|account| account["account"] == name)
                .cloned()
                .unwrap_or(Value::Null)
        };
        for read in [
            engine.snapshot_at(&[], None, PACE_NOW).unwrap(),
            engine.pace_snapshot_at(&[], None, PACE_NOW).unwrap(),
        ] {
            assert_eq!(account(&read, "claude-acct")["plan"], exposed);
            for other in read["accounts"].as_array().unwrap() {
                if other["account"] != "claude-acct" {
                    assert!(other.get("plan").is_none());
                }
            }
        }
        // Agent reads never carry it.
        for read in [
            engine.capacity_at(None, PACE_NOW).unwrap(),
            engine.pace_capacity_at(None, PACE_NOW).unwrap(),
        ] {
            assert!(!read.to_string().contains("price_usd"));
        }

        // A stale revision is refused with the current plan and is not recorded.
        let stale = engine
            .setting_change_at(
                plan_write("claude-acct", Some((30.0, "month", None)), 0, ID2),
                Some(OWNER),
                PACE_NOW,
            )
            .unwrap();
        assert_eq!(stale["status"], "conflict");
        assert_eq!(stale["plan_revision"], 1);
        assert_eq!(stale["expected_revision"], 0);
        assert_eq!(stale["plan"], stored);
        // The same id, actor and payload replays the original result, even when stale.
        let mut replayed = first.clone();
        replayed["replayed"] = json!(true);
        assert_eq!(
            engine
                .setting_change_at(set.clone(), Some(OWNER), PACE_NOW + 10.0)
                .unwrap(),
            replayed
        );
        // Another payload or actor for the id conflicts.
        assert_eq!(
            engine.setting_change_at(
                plan_write("claude-acct", Some((25.0, "month", None)), 0, ID1),
                Some(OWNER),
                PACE_NOW
            ),
            Err("request_conflict")
        );
        assert_eq!(
            engine.setting_change_at(set, Some(OWNER + 1), PACE_NOW),
            Err("request_conflict")
        );
        let list = engine.plan_list(Some(OWNER)).unwrap();
        assert_eq!(list["plans"], json!([stored]));
        assert_eq!(
            account(&list, "claude-acct"),
            json!({"account":"claude-acct","plan":stored})
        );

        let cleared = engine
            .setting_change_at(
                plan_write("claude-acct", None, 1, ID2),
                Some(OWNER + 1),
                PACE_NOW,
            )
            .unwrap();
        assert_eq!(cleared["status"], "applied");
        assert_eq!(cleared["plan_revision"], 2);
        assert_eq!(cleared["plan"], Value::Null);
        assert_eq!(cleared["previous"], stored);
        assert!(
            account(
                &engine.snapshot_at(&[], None, PACE_NOW).unwrap(),
                "claude-acct"
            )
            .get("plan")
            .is_none()
        );

        let page = engine
            .setting_audit::<plan::SetPlan>(Some(1), None)
            .unwrap();
        assert_eq!(page["plan_revision"], 2);
        let entries = page["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["revision"], 2);
        assert_eq!(entries[0]["action"], "clear");
        assert_eq!(entries[0]["account"], "claude-acct");
        assert_eq!(entries[0]["actor_uid"], OWNER + 1);
        assert_eq!(entries[0]["old"], stored);
        assert_eq!(entries[0]["new"], Value::Null);
        assert_eq!(entries[0]["request_id"], ID2);
        let before = page["next_before"].as_i64().unwrap();
        let rest = engine
            .setting_audit::<plan::SetPlan>(Some(1), Some(before))
            .unwrap();
        let entries = rest["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["action"], "set");
        assert_eq!(entries[0]["actor_uid"], OWNER);
        assert_eq!(entries[0]["at"], PACE_NOW);
        assert_eq!(rest["next_before"], Value::Null);
        assert_eq!(
            engine.setting_audit::<plan::SetPlan>(Some(201), None),
            Err("invalid_request")
        );
        // The priority rules and their revision are untouched.
        let priority = engine.priority_list_at(Some(OWNER), PACE_NOW).unwrap();
        assert_eq!(priority["priority_revision"], 0);
        assert_eq!(priority["rules"], json!([]));
    }

    /// An observe-only account, listed only to the owner, exposes its plan too.
    #[test]
    fn plan_is_published_for_an_observe_only_account() {
        let (_root, engine) = observe_engine("claude");
        engine
            .setting_change_at(
                plan_write("claude-owner-acct", Some((200.0, "month", None)), 0, ID1),
                Some(OWNER),
                PACE_NOW,
            )
            .unwrap();
        let exposed = json!({"price_usd":200.0,"period":"month","set_at":PACE_NOW,"revision":1});
        for read in [
            engine.snapshot_at(&[], None, PACE_NOW).unwrap(),
            engine.pace_snapshot_at(&[], None, PACE_NOW).unwrap(),
        ] {
            let owner = read["accounts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|account| account["account"] == "claude-owner-acct")
                .unwrap();
            assert_eq!(owner["plan"], exposed);
        }
        assert_eq!(
            engine.pace_capacity_at(None, PACE_NOW).unwrap()["priority_revision"],
            0
        );
    }

    /// Builds a model-rule write as the IPC layer would; `set` is the expiry of
    /// an exclusion.
    fn model_change(
        provider: &str,
        model: &str,
        set: Option<&str>,
        expected: u64,
        id: &str,
    ) -> priority::Change {
        let mut request = crate::ipc::Request {
            version: 1,
            method: if set.is_some() {
                "priority_set"
            } else {
                "priority_clear"
            }
            .into(),
            provider: Some(provider.into()),
            model: Some(model.into()),
            expected_revision: Some(expected),
            request_id: Some(id.into()),
            ..Default::default()
        };
        if let Some(expiry) = set {
            request.excluded = Some(true);
            request.expiry = Some(expiry.into());
        }
        priority_change(&request).unwrap()
    }

    /// The capacity entry of one provider's model.
    fn model_of<'a>(capacity: &'a Value, provider: &str, model: &str) -> &'a Value {
        capacity["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["provider"] == provider)
            .unwrap()["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["model"] == model)
            .unwrap()
    }

    /// A model exclusion blocks only that model, in both pace reads and the
    /// hook, is listed apart from provider rules and ends with its expiry.
    #[test]
    fn model_exclusion_blocks_only_its_model_and_expires() {
        let (_root, engine) = priority_engine("[1000]");
        let before = engine.pace_capacity_at(None, PACE_NOW).unwrap();
        let hook = |capacity: &Value| {
            crate::pace_view::hook_block(capacity.clone(), crate::capacity::HOOK_DEFAULT_CHARS)
                .unwrap()
                .unwrap()
        };
        let applied = engine
            .priority_change_at(
                model_change("claude", "sonnet", Some("day"), 0, ID1),
                Some(OWNER),
                PACE_NOW,
            )
            .unwrap();
        assert_eq!(applied["model"], "sonnet");
        assert_eq!(applied["rule"]["model"], "sonnet");
        assert_eq!(applied["rule"]["expires_at"], PACE_NOW + 86_400.0);

        let after = engine.pace_capacity_at(None, PACE_NOW).unwrap();
        let sonnet = model_of(&after, "claude", "sonnet");
        assert_eq!(sonnet["eligibility"], "blocked");
        assert_eq!(sonnet["reason_code"], "owner_excluded");
        assert_eq!(sonnet["effective_score"], Value::Null);
        assert_eq!(sonnet["priority_expires_at"], PACE_NOW + 86_400.0);
        for (provider, model) in [
            ("claude", "opus"),
            ("claude", "fable"),
            ("opencode-go", "kimi"),
        ] {
            assert_eq!(
                model_of(&after, provider, model),
                model_of(&before, provider, model)
            );
        }
        let snapshot = engine.pace_snapshot_at(&[], None, PACE_NOW).unwrap();
        assert_eq!(
            pace_binding_of(&snapshot, "sonnet")["reason_code"],
            "owner_excluded"
        );
        assert_ne!(
            pace_binding_of(&snapshot, "opus")["reason_code"],
            "owner_excluded"
        );
        assert!(hook(&after).text.contains("excluded by owner"));
        assert_ne!(hook(&after).digest, hook(&before).digest);

        let list = engine.priority_list_at(Some(OWNER), PACE_NOW).unwrap();
        assert_eq!(list["rules"], json!([]));
        assert_eq!(list["model_rules"][0]["model"], "sonnet");
        assert_eq!(list["model_rules"][0]["status"], "active");
        assert_eq!(
            list["providers"][0]["models"],
            json!(["opus", "sonnet", "fable"])
        );

        let later = PACE_NOW + 86_400.0;
        let expired = engine.pace_capacity_at(None, later).unwrap();
        let sonnet = model_of(&expired, "claude", "sonnet");
        assert_ne!(sonnet["reason_code"], "owner_excluded");
        assert_eq!(sonnet["priority_expires_at"], Value::Null);
        let list = engine.priority_list_at(Some(OWNER), later).unwrap();
        assert_eq!(list["model_rules"][0]["status"], "expired");

        // Stale evidence does not lift an exclusion.
        engine
            .priority_change_at(
                model_change("claude", "sonnet", Some("forever"), 1, ID2),
                Some(OWNER),
                later,
            )
            .unwrap();
        let stale = engine.pace_capacity_at(None, later).unwrap();
        let sonnet = model_of(&stale, "claude", "sonnet");
        assert_eq!(sonnet["reason_code"], "owner_excluded");
        assert_eq!(sonnet["eligibility"], "blocked");
    }

    /// A provider rule and a model rule coexist: two exclusions end with the
    /// later one, and a factor keeps applying to the other models only.
    #[test]
    fn provider_and_model_rules_combine() {
        let (_root, engine) = priority_engine("[1000]");
        let write = |change: priority::Change, at: f64| {
            let result = engine.priority_change_at(change, Some(OWNER), at).unwrap();
            assert_eq!(result["status"], "applied");
        };
        let expiry = |model: &str| {
            let capacity = engine.pace_capacity_at(None, PACE_NOW + 20.0).unwrap();
            let entry = model_of(&capacity, "claude", model).clone();
            assert_eq!(entry["reason_code"], "owner_excluded");
            entry["priority_expires_at"].clone()
        };
        let day = PACE_NOW + 86_400.0;
        write(
            change("claude", Some((None, Some(true), "day")), 0, ID1),
            PACE_NOW,
        );
        write(
            model_change("claude", "sonnet", Some("forever"), 1, ID2),
            PACE_NOW,
        );
        assert_eq!(expiry("sonnet"), Value::Null);
        assert_eq!(expiry("opus"), day);

        write(
            model_change("claude", "sonnet", Some("day"), 2, ID3),
            PACE_NOW + 10.0,
        );
        assert_eq!(expiry("sonnet"), day + 10.0);
        // The provider's end is the later one.
        write(
            change("claude", Some((None, Some(true), "day")), 3, ID4),
            PACE_NOW + 20.0,
        );
        assert_eq!(expiry("sonnet"), day + 20.0);
        write(
            change(
                "claude",
                Some((None, Some(true), "forever")),
                4,
                "55555555-5555-4555-8555-555555555555",
            ),
            PACE_NOW + 20.0,
        );
        assert_eq!(expiry("sonnet"), Value::Null);

        write(
            change(
                "claude",
                Some((Some(2.0), None, "forever")),
                5,
                "66666666-6666-4666-8666-666666666666",
            ),
            PACE_NOW + 20.0,
        );
        let capacity = engine.pace_capacity_at(None, PACE_NOW + 20.0).unwrap();
        assert_eq!(
            model_of(&capacity, "claude", "opus")["effective_multiplier"],
            2.0
        );
        let sonnet = model_of(&capacity, "claude", "sonnet");
        assert_eq!(sonnet["reason_code"], "owner_excluded");
        assert_eq!(sonnet["priority_expires_at"], day + 10.0);
    }

    /// Model rules are validated, share the revision, replay and audit, and
    /// leave provider writes exactly as before.
    #[test]
    fn model_rule_writes_are_validated_replayed_and_audited() {
        let (_root, engine) = priority_engine("[1000]");
        let request = |multiplier: Option<f64>, expiry: &str| crate::ipc::Request {
            version: 1,
            method: "priority_set".into(),
            provider: Some("claude".into()),
            model: Some("opus".into()),
            multiplier,
            excluded: multiplier.is_none().then_some(true),
            expiry: Some(expiry.into()),
            expected_revision: Some(0),
            request_id: Some(ID1.into()),
            ..Default::default()
        };
        for bad in [request(Some(2.0), "day"), request(None, "until_reset")] {
            assert_eq!(priority_change(&bad), Err("invalid_request"));
        }
        let write =
            |change: priority::Change| engine.priority_change_at(change, Some(OWNER), PACE_NOW);
        for (provider, model, set, error) in [
            ("claude", "nope", Some("day"), "unknown_model"),
            ("claude", "nope", None, "unknown_model"),
            ("claude", "kimi", Some("day"), "unknown_model"),
            ("nope", "opus", Some("day"), "unknown_provider"),
            ("nope", "opus", None, "unknown_provider"),
        ] {
            assert_eq!(
                write(model_change(provider, model, set, 0, ID1)),
                Err(error),
                "{provider} {model} {set:?}"
            );
        }

        let plain = change("claude", Some((Some(2.0), None, "day")), 0, ID1);
        assert_eq!(
            plain.payload(),
            r#"{"expected_revision":0,"provider":"claude","set":{"excluded":false,"expiry":"day","multiplier":2.0,"reason":null},"#
                .trim_end_matches(',')
                .to_owned()
                + "}"
        );
        let first = write(plain).unwrap();
        assert!(first.get("model").is_none() && first["rule"].get("model").is_none());

        let set = model_change("claude", "opus", Some("forever"), 1, ID2);
        let applied = write(set.clone()).unwrap();
        assert_eq!(applied["priority_revision"], 2);
        assert_eq!(write(set).unwrap()["replayed"], true);
        assert_eq!(
            write(model_change("claude", "fable", Some("forever"), 2, ID2)),
            Err("request_conflict")
        );
        let stale = write(model_change("claude", "opus", None, 0, ID3)).unwrap();
        assert_eq!(stale["status"], "conflict");
        assert_eq!(stale["model"], "opus");
        assert_eq!(stale["rule"]["model"], "opus");
        let cleared = write(model_change("claude", "opus", None, 2, ID3)).unwrap();
        assert_eq!(cleared["previous"]["model"], "opus");
        assert_eq!(cleared["rule"], Value::Null);
        // A clear without a stored rule is recorded with its model.
        write(model_change("claude", "fable", None, 3, ID4)).unwrap();

        let audit = engine.priority_audit_at(None, None, PACE_NOW).unwrap();
        let models: Vec<Option<&str>> = audit["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry.get("model").and_then(Value::as_str))
            .collect();
        assert_eq!(models, [Some("fable"), Some("opus"), Some("opus"), None]);
        let list = engine.priority_list_at(Some(OWNER), PACE_NOW).unwrap();
        assert_eq!(list["rules"][0]["multiplier"], 2.0);
        assert_eq!(list["model_rules"], json!([]));

        // A stored rule of a model no longer configured can still be cleared.
        engine
            .store
            .lock()
            .unwrap()
            .priority_write(
                &priority::Change {
                    provider: "claude".into(),
                    model: Some("retired".into()),
                    set: Some(priority::set_rule(None, Some(true), Some("forever"), None).unwrap()),
                    expected_revision: 4,
                    request_id: "55555555-5555-4555-8555-555555555555".into(),
                },
                None,
                OWNER,
                PACE_NOW,
            )
            .unwrap();
        let gone = write(model_change(
            "claude",
            "retired",
            None,
            5,
            "66666666-6666-4666-8666-666666666666",
        ))
        .unwrap();
        assert_eq!(gone["status"], "applied");
    }

    /// Builds a `label_set` or `label_clear` request.
    fn label_request(
        account: &str,
        label: Option<&str>,
        expected: u64,
        id: &str,
    ) -> crate::ipc::Request {
        crate::ipc::Request {
            version: 1,
            method: if label.is_some() {
                "label_set"
            } else {
                "label_clear"
            }
            .into(),
            account: Some(account.into()),
            label: label.map(str::to_owned),
            expected_revision: Some(expected),
            request_id: Some(id.into()),
            ..Default::default()
        }
    }

    /// Labels follow the plan-price rules, show on both snapshots and reach no
    /// ranking or agent-facing text.
    #[test]
    fn label_writes_are_audited_published_and_hidden_from_agents() {
        let (_root, engine) = priority_engine("[1000]");
        // Adopt the writer configuration before the baseline reads.
        engine.reload().unwrap();
        let write = |account: &str, label: Option<&str>, expected, id| {
            label_change(&label_request(account, label, expected, id))
                .and_then(|change| engine.setting_change_at(change, Some(OWNER), PACE_NOW))
        };
        let reads = || {
            [
                engine.snapshot_at(&[], None, PACE_NOW).unwrap(),
                engine.pace_snapshot_at(&[], None, PACE_NOW).unwrap(),
            ]
        };
        let labels = |read: &Value| -> BTreeMap<String, Value> {
            read["accounts"]
                .as_array()
                .unwrap()
                .iter()
                .map(|account| {
                    let name = account["account"].as_str().unwrap().to_owned();
                    (name, account.get("label").unwrap().clone())
                })
                .collect()
        };
        for read in reads() {
            assert!(labels(&read).values().all(Value::is_null));
        }
        let agent_reads = || {
            [
                engine.capacity_at(None, PACE_NOW).unwrap(),
                engine.pace_capacity_at(None, PACE_NOW).unwrap(),
            ]
        };
        let before = agent_reads();

        for bad in ["  ", "a\u{202e}b", "a\nb", &"a".repeat(65)] {
            assert_eq!(
                write("claude-acct", Some(bad), 0, ID1),
                Err("invalid_request")
            );
        }
        assert_eq!(write("nope", Some("Mine"), 0, ID1), Err("unknown_account"));
        let first = write("claude-acct", Some(" Private Name "), 0, ID1).unwrap();
        let stored = json!({"account":"claude-acct","label":"Private Name","set_at":PACE_NOW,
            "set_by_uid":OWNER,"revision":1});
        assert_eq!(first["status"], "applied");
        assert_eq!(first["label"], stored);
        assert_eq!(first["label_revision"], 1);
        assert_eq!(
            write("claude-acct", Some("Private Name"), 0, ID1).unwrap()["replayed"],
            true
        );
        assert_eq!(
            write("claude-acct", Some("Other"), 0, ID1),
            Err("request_conflict")
        );
        let stale = write("claude-acct", Some("Other"), 0, ID2).unwrap();
        assert_eq!(stale["status"], "conflict");
        assert_eq!(stale["label"], stored);

        let list = engine.label_list(Some(OWNER)).unwrap();
        assert_eq!(list["label_revision"], 1);
        assert_eq!(list["can_write"], true);
        assert!(list["evaluated_at"].is_f64());
        assert_eq!(list["labels"], json!([stored]));
        assert_eq!(
            list["accounts"][0],
            json!({"account":"claude-acct","label":stored})
        );
        for read in reads() {
            let labels = labels(&read);
            assert_eq!(labels["claude-acct"], "Private Name");
            assert_eq!(labels["oc-acct"], Value::Null);
        }
        assert_eq!(agent_reads(), before);
        let [capacity, pace] = agent_reads();
        let limit = crate::capacity::HOOK_DEFAULT_CHARS;
        for text in [
            crate::capacity::hook_block(capacity, limit).unwrap().text,
            crate::pace_view::hook_block(pace, limit)
                .unwrap()
                .unwrap()
                .text,
        ] {
            assert!(!text.contains("Private Name"));
        }

        let cleared = write("claude-acct", None, 1, ID2).unwrap();
        assert_eq!(cleared["previous"], stored);
        assert_eq!(cleared["label"], Value::Null);
        let audit = engine.setting_audit::<label::SetLabel>(None, None).unwrap();
        assert_eq!(audit["label_revision"], 2);
        assert_eq!(audit["entries"][0]["action"], "clear");
        assert_eq!(audit["entries"][0]["old"], stored);
        assert_eq!(audit["entries"][1]["new"], stored);
        // Plan and priority revisions are their own.
        assert_eq!(engine.plan_list(Some(OWNER)).unwrap()["plan_revision"], 0);
        assert_eq!(
            engine.priority_list_at(Some(OWNER), PACE_NOW).unwrap()["priority_revision"],
            0
        );
    }

    #[test]
    fn snapshot_v2_fixture() {
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let home = root.path().join("home");
        let config_path = root.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
[[sources]]
account = "acct-test"
provider = "codex"
auth_family = "openai"
credential = "native:codex"
native_directory = "/synthetic"
models = [{ id = "model-a" }]
[sources.harness]
id = "codex"
binary = "/bin/true"
[sources.collector]
command = "/bin/true"
source = "fixture-source"
"#,
        )
        .unwrap();
        let engine = Engine::open(&home, &config_path).unwrap();
        let account: AccountId = "acct-test".parse().unwrap();
        let config_revision = engine.settings.lock().unwrap().revision.clone();
        *engine.last_round.lock().unwrap() = Some(RoundReport {
            observed_at: 10000.0,
            ok: false,
            error: None,
            config_revision: Some(config_revision.clone()),
            sources: vec![SourceReport {
                account: "acct-test".into(),
                provider: "codex".into(),
                source: "fixture-source".into(),
                status: "failed",
                windows: 0,
                issues: vec!["collector_timeout".into()],
            }],
        });
        let mut unknown = engine
            .snapshot_at(&["acct-test".into()], Some("model-a"), 10000.0)
            .unwrap();
        unknown["source_epoch"] = json!("00000000000000000000000000000000");
        unknown["config_revision"] =
            json!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        unknown["coverage"]["last_collection"]["config_revision"] =
            unknown["config_revision"].clone();
        let expected_unknown: Value =
            serde_json::from_str(include_str!("../tests/fixtures/unknown-snapshot-v2.json"))
                .unwrap();
        assert_eq!(json!({"version":1,"result":unknown}), expected_unknown);
        let scope = CollectorScope {
            runtime: "codex".into(),
            source: "fixture-source".into(),
            models: BTreeSet::from(["model-a".into()]),
        };
        let raw = json!({"version":1,"reset_credits":{"known":true,"available_count":2,"credits":[{
            "id":"fixture-credit","provider_kind":"FIVE_HOUR","label":"Fixture credit","scope":"five_hour",
            "resets_left":null,"usable_now":true,"granted_at":600,"expires_at":36000
        }]},"windows":[{"pool":"primary","window":"five_hour",
            "models":["model-a"],"remaining_percent":80,"observed_at":10000,
            "valid_until":10900,"reset_at":20000}]});
        let snapshot =
            normalize_collector_output(&account, &scope, &raw, 10000.0, 256, 256).unwrap();
        engine
            .store
            .lock()
            .unwrap()
            .record_snapshot("codex", &snapshot, 1000, 10000.0)
            .unwrap();
        *engine.last_round.lock().unwrap() = Some(RoundReport {
            observed_at: 10000.0,
            ok: true,
            error: None,
            config_revision: Some(config_revision),
            sources: vec![SourceReport {
                account: "acct-test".into(),
                provider: "codex".into(),
                source: "fixture-source".into(),
                status: "collected",
                windows: 1,
                issues: vec![],
            }],
        });
        let mut result = engine
            .snapshot_at(&["acct-test".into()], Some("model-a"), 10000.0)
            .unwrap();
        result["source_epoch"] = json!("00000000000000000000000000000000");
        result["config_revision"] =
            json!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        result["coverage"]["last_collection"]["config_revision"] =
            result["config_revision"].clone();
        let expected: Value =
            serde_json::from_str(include_str!("../tests/fixtures/snapshot-v2.json")).unwrap();
        assert_eq!(json!({"version":1,"result":result}), expected);
        let zero = json!({"version":1,"reset_credits":{"known":false,"available_count":null,"credits":[]},
            "windows":[{"pool":"primary","window":"five_hour",
            "models":["model-a"],"remaining_percent":0,"observed_at":10001,
            "valid_until":10901,"reset_at":20000}]});
        let zero = normalize_collector_output(&account, &scope, &zero, 10001.0, 256, 256).unwrap();
        engine
            .store
            .lock()
            .unwrap()
            .record_snapshot("codex", &zero, 1000, 10001.0)
            .unwrap();
        let config_revision = engine.settings.lock().unwrap().revision.clone();
        *engine.last_round.lock().unwrap() = Some(RoundReport {
            observed_at: 10001.0,
            ok: true,
            error: None,
            config_revision: Some(config_revision),
            sources: vec![SourceReport {
                account: "acct-test".into(),
                provider: "codex".into(),
                source: "fixture-source".into(),
                status: "collected",
                windows: 1,
                issues: vec![],
            }],
        });
        let mut exhausted = engine
            .snapshot_at(&["acct-test".into()], Some("model-a"), 10001.0)
            .unwrap();
        exhausted["source_epoch"] = json!("00000000000000000000000000000000");
        exhausted["config_revision"] =
            json!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        exhausted["coverage"]["last_collection"]["config_revision"] =
            exhausted["config_revision"].clone();
        let expected_exhausted: Value =
            serde_json::from_str(include_str!("../tests/fixtures/exhausted-snapshot-v2.json"))
                .unwrap();
        assert_eq!(json!({"version":1,"result":exhausted}), expected_exhausted);
    }
}

/// Builds a validated priority write from a `priority_set` or `priority_clear` request.
fn priority_change(request: &crate::ipc::Request) -> Result<priority::Change, &'static str> {
    let (Some(provider), Some(request_id), Some(expected_revision)) = (
        request.provider.as_ref(),
        request.request_id.as_ref(),
        request.expected_revision,
    ) else {
        return Err("invalid_request");
    };
    if !redeem::valid_request_id(request_id) {
        return Err("invalid_request");
    }
    let set = match request.method.as_str() {
        "priority_set" => Some(priority::set_rule(
            request.multiplier,
            request.excluded,
            request.expiry.as_deref(),
            request.reason.as_deref(),
        )?),
        _ => None,
    };
    let set = match set {
        Some(set) if request.model.is_some() => Some(priority::model_rule(set)?),
        set => set,
    };
    Ok(priority::Change {
        provider: provider.clone(),
        model: request.model.clone(),
        set,
        expected_revision,
        request_id: request_id.clone(),
    })
}

/// Builds a validated account setting write. Methods ending in `_set` take their
/// value from `set`; the others clear.
fn setting_change<S: AccountSetting>(
    request: &crate::ipc::Request,
    set: impl FnOnce(&crate::ipc::Request) -> Result<S, &'static str>,
) -> Result<setting::Change<S>, &'static str> {
    let (Some(account), Some(request_id), Some(expected_revision)) = (
        request.account.as_deref(),
        request.request_id.as_deref(),
        request.expected_revision,
    ) else {
        return Err("invalid_request");
    };
    if !redeem::valid_request_id(request_id) {
        return Err("invalid_request");
    }
    let set = request
        .method
        .ends_with("_set")
        .then(|| set(request))
        .transpose()?;
    Ok(setting::Change {
        account: account.to_owned(),
        set,
        expected_revision,
        request_id: request_id.to_owned(),
    })
}

/// Builds a validated plan write from a `plan_set` or `plan_clear` request.
fn plan_change(
    request: &crate::ipc::Request,
) -> Result<setting::Change<plan::SetPlan>, &'static str> {
    setting_change(request, |request| {
        plan::set_plan(
            request.price_usd.ok_or("invalid_request")?,
            request.period.as_deref(),
            request.note.as_deref(),
        )
    })
}

/// Builds a validated label write from a `label_set` or `label_clear` request.
fn label_change(
    request: &crate::ipc::Request,
) -> Result<setting::Change<label::SetLabel>, &'static str> {
    setting_change(request, |request| {
        label::set_label(request.label.as_deref().ok_or("invalid_request")?)
    })
}

/// Maps a priority store refusal to its public protocol code.
fn priority_error(error: PriorityError) -> &'static str {
    match error {
        PriorityError::Conflict => "request_conflict",
        PriorityError::Store => "storage_error",
    }
}

/// Maps a redemption store refusal to its public protocol code.
fn redeem_error(error: RedeemError) -> &'static str {
    match error {
        RedeemError::Conflict => "request_conflict",
        RedeemError::Unknown => "unknown_request",
        RedeemError::Store => "storage_error",
    }
}

/// Waits for a cooperative stop signal or the sender's disappearance.
async fn stopped(mut shutdown: watch::Receiver<bool>) {
    loop {
        if *shutdown.borrow() || shutdown.changed().await.is_err() {
            return;
        }
    }
}

/// Owns the local API, collector task, signal handling, and their shutdown.
pub(crate) async fn serve(
    engine: Arc<Engine>,
    socket: PathBuf,
    allowed_uids: Vec<u32>,
    redeem_uids: Vec<u32>,
) -> Result<(), String> {
    // A redemption UID must already be able to connect; it gains no read access here.
    if redeem_uids
        .iter()
        .any(|uid| *uid != crate::ipc::owner_uid() && !allowed_uids.contains(uid))
    {
        return Err("redeem_uid_not_allowed".into());
    }
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|_| "signal_setup_failed".to_owned())?;
    let (stop, receiver) = watch::channel(false);
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let api_engine = Arc::clone(&engine);
    let api_stop = receiver.clone();
    let mut server = tokio::spawn(async move {
        crate::ipc::serve_ready(
            &socket,
            allowed_uids,
            redeem_uids,
            move |request| {
                let result = match request.method.as_str() {
                    "status" => api_engine.status(),
                    "scope_options" => api_engine.scope_options(),
                    "snapshot" => api_engine.snapshot(&request.accounts, request.model.as_deref()),
                    "capacity" => api_engine.capacity(request.model.as_deref()),
                    "pace_snapshot" => {
                        api_engine.pace_snapshot(&request.accounts, request.model.as_deref())
                    }
                    "pace_capacity" => api_engine.pace_capacity(request.model.as_deref()),
                    "ingest" => request
                        .observation
                        .ok_or("invalid_observation")
                        .and_then(|value| api_engine.ingest(value)),
                    "redeem_reset_credit" => match (
                        request.account.as_deref(),
                        request.credit_id.as_deref(),
                        request.request_id.as_deref(),
                    ) {
                        (Some(account), Some(credit), Some(id)) => {
                            api_engine.redeem_request(account, credit, id)
                        }
                        _ => Err("invalid_request"),
                    },
                    "redeem_status" => request
                        .request_id
                        .as_deref()
                        .ok_or("invalid_request")
                        .and_then(|id| api_engine.redeem_status(id)),
                    "redeem_claim" => request
                        .account
                        .as_deref()
                        .ok_or("invalid_request")
                        .and_then(|account| api_engine.redeem_claim(account)),
                    "redeem_report" => request
                        .outcome
                        .ok_or("invalid_request")
                        .and_then(|outcome| api_engine.redeem_report(outcome)),
                    "priority_list" => api_engine.priority_list(request.peer_uid),
                    "priority_audit" => api_engine.priority_audit(request.limit, request.before),
                    "priority_set" | "priority_clear" => priority_change(&request)
                        .and_then(|change| api_engine.priority_change(change, request.peer_uid)),
                    "plan_list" => api_engine.plan_list(request.peer_uid),
                    "plan_audit" => {
                        api_engine.setting_audit::<plan::SetPlan>(request.limit, request.before)
                    }
                    "plan_set" | "plan_clear" => plan_change(&request)
                        .and_then(|change| api_engine.setting_change(change, request.peer_uid)),
                    "label_list" => api_engine.label_list(request.peer_uid),
                    "label_audit" => {
                        api_engine.setting_audit::<label::SetLabel>(request.limit, request.before)
                    }
                    "label_set" | "label_clear" => label_change(&request)
                        .and_then(|change| api_engine.setting_change(change, request.peer_uid)),
                    _ => Err("unsupported_method"),
                };
                match result {
                    Ok(value) => crate::ipc::Reply::ok(value),
                    Err(code) => crate::ipc::Reply::error(code),
                }
            },
            stopped(api_stop),
            ready_tx,
        )
        .await
    });
    tokio::select! {
        ready = ready_rx => {
            if ready.is_err() {
                return server.await.map_err(|_| "api_task_failed".to_owned())?.and(Err("api_start_failed".into()));
            }
        }
        result = &mut server => {
            return result.map_err(|_| "api_task_failed".to_owned())?.and(Err("api_stopped".into()));
        }
    }
    let mut worker = tokio::spawn(Arc::clone(&engine).poll(receiver));
    let mut server_result = None;
    let mut worker_result = None;
    let mut failure = None;
    tokio::select! {
        result = &mut server => { server_result = Some(result); failure = Some("api_stopped".to_owned()); }
        result = &mut worker => { worker_result = Some(result); failure = Some("poller_stopped".to_owned()); }
        result = tokio::signal::ctrl_c() => { if result.is_err() { failure = Some("signal_failed".to_owned()); } }
        _ = term.recv() => {}
    }
    let _ = stop.send(true);
    let server_result = match server_result {
        Some(result) => result,
        None => server.await,
    };
    let worker_result = match worker_result {
        Some(result) => result,
        None => worker.await,
    };
    server_result.map_err(|_| "api_task_failed".to_owned())??;
    worker_result.map_err(|_| "poller_task_failed".to_owned())?;
    match failure {
        Some(code) => Err(code),
        None => Ok(()),
    }
}

/// A current forecast of one physical window and its exact model membership.
#[derive(Serialize)]
struct WindowView {
    runtime: String,
    lane: String,
    pool: String,
    source: String,
    window: String,
    target: Option<String>,
    models: Option<BTreeSet<String>>,
    observed_at: Option<f64>,
    valid_until: Option<f64>,
    last_remaining_percent: Option<f64>,
    last_reset_at: Option<f64>,
    forecast: Forecast,
    evaluation: Option<WindowExplanation>,
}

/// Clock validity of a model's state class for the evaluated snapshot.
#[derive(Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum StateValidity {
    /// The state class may change at this exclusive Unix-seconds boundary.
    Until { at: f64 },
    /// An active latch has no clock reset; a new decision must still reread Quota.
    LatchedNoReset,
    /// The state class is already unknown.
    Unknown,
}

/// One configured provider/model view, using the quota-only score from agent-run.
#[derive(Serialize)]
struct ModelView {
    provider: String,
    model: String,
    native_model: String,
    state: &'static str,
    state_validity: StateValidity,
    quota_score: Option<f64>,
    limiting_window: Option<Value>,
    remaining_percent: Option<f64>,
    burn_percent_per_hour: Option<f64>,
    #[serde(flatten)]
    rates: RateEvidence,
    reset_at: Option<f64>,
    risk: String,
    evidence: &'static str,
    newest_observed_at: Option<f64>,
    exhausted_until: Option<f64>,
    pools: Vec<String>,
}

/// A persistent exhausted window, including whether its known reset has passed.
#[derive(Serialize)]
struct LatchView {
    lane: String,
    pool: String,
    source: String,
    window: String,
    observed_at: f64,
    reset_at: Option<f64>,
    models: Option<BTreeSet<String>>,
    active: bool,
}

/// A bounded account response, with physical windows emitted once rather than per alias.
#[derive(Serialize)]
struct AccountView {
    reset_credits: crate::quota::ResetCreditSnapshot,
    #[serde(skip_serializing_if = "Option::is_none")]
    credit_balance: Option<crate::quota::CreditBalance>,
    account: String,
    models: Vec<ModelView>,
    windows: Vec<WindowView>,
    latches: Vec<LatchView>,
    advice: Vec<advice::CapacityAdvice>,
    advice_key: String,
    /// True when every source of the account is `observe_only`: shown to the
    /// owner, never offered to agents. Omitted otherwise.
    #[serde(skip_serializing_if = "is_false")]
    observe_only: bool,
    /// Owner plan price of the account (`price_usd`, `period`, `set_at`,
    /// `revision`): read as null when omitted.
    #[serde(skip_serializing_if = "Option::is_none")]
    plan: Option<Value>,
    /// Owner display name, or null. Presentation only.
    label: Option<String>,
    /// Non-secret subscription identity (`title`, `email`, `organization`, `plan`,
    /// `source`; each optional): omitted when nothing is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    identity: Option<Value>,
    /// Last probe failure per collector source (`source`, `code`, `since`, `updated_at`,
    /// optional `login_hint`): omitted while every source collects normally.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    probe_failures: Vec<ProbeFailureView>,
    /// Pace windows and binding decisions, published only by the pace reads.
    #[serde(skip)]
    pace: PaceAccountView,
}

/// Merges the owner-set title with the collector-observed identity into the published
/// object. Absent facts are omitted, and `None` means nothing is known.
fn published_identity(
    title: Option<&str>,
    observed: Option<&crate::quota::AccountIdentity>,
) -> Option<Value> {
    let mut object = serde_json::Map::new();
    let facts = [
        ("title", title),
        ("email", observed.and_then(|value| value.email.as_deref())),
        (
            "organization",
            observed.and_then(|value| value.organization.as_deref()),
        ),
        ("plan", observed.and_then(|value| value.plan.as_deref())),
        ("source", observed.and_then(|value| value.source.as_deref())),
    ];
    for (key, value) in facts {
        if let Some(value) = value {
            object.insert(key.to_owned(), Value::String(value.to_owned()));
        }
    }
    (!object.is_empty()).then_some(Value::Object(object))
}

/// Whether a boolean is false, to omit default flags from the wire.
fn is_false(value: &bool) -> bool {
    !*value
}

/// Returns whether an account is a Claude subscription subject to the owner reserve.
///
/// The reserve applies only when the source opts in with `owner_reserve = true`, i.e.
/// when the owner's own sessions share the subscription with agents. An
/// observe-only source is never shared with agents, so it never carries a reserve.
fn claude_subscription(config: &QuotaConfig, account: &AccountId) -> bool {
    config.sources.iter().any(|source| {
        // GLM and OpenCode Go also run through Claude Code with an Anthropic-style
        // API; only the Claude provider itself can carry the owner reserve.
        &source.account == account
            && source.provider.as_str() == "claude"
            && source.owner_reserve
            && !source.observe_only
    })
}

/// Evaluates shared windows first so model-scoped windows can use their balance.
///
/// A latch whose window has no stored row still yields an exhausted window.
fn pace_windows(
    windows: &[WindowView],
    latches: &[LatchView],
    anchors: &BTreeMap<(String, String, String), pace::Anchor>,
    claude: bool,
    at: f64,
) -> Vec<PaceWindowView> {
    let scope = |lane: &str| {
        if lane.starts_with("model:") {
            "model"
        } else {
            "shared"
        }
    };
    let reserve_adjusted =
        |lane: &str, window: &str| claude && window == "seven_day" && scope(lane) == "shared";
    let evaluate = |window: &WindowView, cap: Option<(&PaceWindowView, f64)>| {
        let latch = latches.iter().find(|latch| {
            latch.active
                && latch.lane == window.lane
                && latch.source == window.source
                && latch.window == window.window
        });
        let prior = anchors
            .get(&(
                window.lane.clone(),
                window.source.clone(),
                window.window.clone(),
            ))
            .and_then(|anchor| anchor.prior_for(window.observed_at, window.last_reset_at));
        let known = window.forecast.known;
        let pace = pace::evaluate(
            &pace::WindowInput {
                window: &window.window,
                remaining_percent: window.last_remaining_percent,
                reset_at: window.last_reset_at,
                observed_at: window.observed_at,
                valid_until: window.valid_until,
                burn_percent_per_hour: window.forecast.burn_percent_per_hour.filter(|_| known),
                burn_span_seconds: window.forecast.burn_span_seconds.filter(|_| known),
                latch: latch.map(|latch| latch.reset_at),
                prior,
                reserve_adjusted: reserve_adjusted(&window.lane, &window.window),
                shared_cap_percent: cap.map(|(_, balance)| balance),
            },
            at,
        );
        PaceWindowView {
            lane: window.lane.clone(),
            source: window.source.clone(),
            window: window.window.clone(),
            label: pace::label(&window.window).to_owned(),
            scope: scope(&window.lane),
            models: window.models.clone(),
            observed_at: window.observed_at,
            valid_until: window.valid_until,
            reset_at: window.last_reset_at,
            last_remaining_percent: window.last_remaining_percent,
            latched: latch.is_some(),
            capped_by: cap
                .filter(|(_, balance)| {
                    pace.effective_remaining_percent == Some(*balance)
                        && pace.remaining_percent.is_some_and(|raw| raw > *balance)
                })
                .map(|(shared, _)| shared.reference()),
            rates: RateEvidence {
                rate_basis: window
                    .forecast
                    .rates
                    .rate_basis
                    .filter(|_| pace.burn_percent_per_hour.is_some()),
                ..window.forecast.rates
            },
            pace,
        }
    };
    let mut result: Vec<_> = windows
        .iter()
        .enumerate()
        .filter(|(_, window)| scope(&window.lane) == "shared")
        .map(|(index, window)| (index, evaluate(window, None)))
        .collect();
    for (index, latch) in latches.iter().enumerate().filter(|(_, latch)| {
        latch.active
            && !windows.iter().any(|window| {
                window.lane == latch.lane
                    && window.source == latch.source
                    && window.window == latch.window
            })
    }) {
        let pace = pace::evaluate(
            &pace::WindowInput {
                window: &latch.window,
                latch: Some(latch.reset_at),
                reserve_adjusted: reserve_adjusted(&latch.lane, &latch.window),
                ..Default::default()
            },
            at,
        );
        result.push((
            windows.len() + index,
            PaceWindowView {
                lane: latch.lane.clone(),
                source: latch.source.clone(),
                window: latch.window.clone(),
                label: pace::label(&latch.window).to_owned(),
                scope: scope(&latch.lane),
                models: latch.models.clone(),
                observed_at: Some(latch.observed_at),
                valid_until: None,
                reset_at: latch.reset_at,
                last_remaining_percent: Some(0.0),
                latched: true,
                capped_by: None,
                rates: RateEvidence::default(),
                pace,
            },
        ));
    }
    let shared_count = result.len();
    for (index, window) in windows.iter().enumerate() {
        let Some(model) = window.lane.strip_prefix("model:") else {
            continue;
        };
        let cap = result[..shared_count]
            .iter()
            .map(|(_, shared)| shared)
            .filter(|shared| {
                shared.scope == "shared"
                    && shared.window == window.window
                    && shared.pace.pace_state != pace::PaceState::Unknown
                    // The lane names the model family (`model:fable`) while membership
                    // lists native ids, so either name may identify the governed model.
                    && (governs(&shared.models, &shared.lane, model)
                        || window.models.as_ref().is_some_and(|models| {
                            models
                                .iter()
                                .any(|native| governs(&shared.models, &shared.lane, native))
                        }))
            })
            .filter_map(|shared| {
                shared
                    .pace
                    .effective_remaining_percent
                    .map(|balance| (shared, balance))
            })
            .min_by(|(_, left), (_, right)| left.total_cmp(right));
        result.push((index, evaluate(window, cap)));
    }
    result.sort_unstable_by_key(|(index, _)| *index);
    result.into_iter().map(|(_, window)| window).collect()
}

/// Decides one binding from its governing pace windows and, for Claude, the owner reserve.
fn pace_binding(
    windows: &[PaceWindowView],
    provider: &str,
    model: &str,
    native_model: &str,
    claude: bool,
    newest_observed_at: Option<f64>,
) -> BindingView {
    let index: Vec<usize> = windows
        .iter()
        .enumerate()
        .filter(|(_, window)| governs(&window.models, &window.lane, native_model))
        .map(|(index, _)| index)
        .collect();
    let governing: Vec<pace::Governing<'_>> = index
        .iter()
        .map(|index| &windows[*index])
        .map(|window| pace::Governing {
            key: (&window.lane, &window.source, &window.window),
            reset_at: window.reset_at,
            pace: &window.pace,
        })
        .collect();
    // The shared weekly counter (Claude `weekly_all`) carries the subscription reserve.
    let reserve = claude.then(|| {
        let weekly: Vec<&pace::WindowPace> = index
            .iter()
            .map(|index| &windows[*index])
            .filter(|window| window.window == "seven_day" && window.scope == "shared")
            .map(|window| &window.pace)
            .collect();
        pace::owner_reserve(&weekly)
    });
    let (decision, selection) = pace::decide(&governing, reserve);
    let reference =
        |selected: Option<usize>| selected.map(|selected| windows[index[selected]].reference());
    let binding_index = selection.binding.map(|binding| index[binding]);
    let evidence = match (decision.pace_state, newest_observed_at) {
        (pace::PaceState::Unknown, Some(_)) => "stale",
        (pace::PaceState::Unknown, None) => "missing",
        _ => "fresh",
    };
    BindingView {
        provider: provider.to_owned(),
        model: model.to_owned(),
        native_model: native_model.to_owned(),
        governing_windows: index
            .iter()
            .map(|index| windows[*index].reference())
            .collect(),
        binding_window: reference(selection.binding),
        suppressed_burn_window: reference(selection.suppressed_burn),
        decision,
        evidence,
        newest_observed_at,
        governing_index: index,
        binding_index,
    }
}

/// Returns whether a stored window governs a native model, including the legacy fallback.
fn governs(membership: &Option<BTreeSet<String>>, lane: &str, model: &str) -> bool {
    match membership {
        Some(models) => models.contains(model),
        None => lane == model,
    }
}

/// Omits derived values outside finite JSON numbers after ranking has used the original forecast.
fn sanitize_derived(forecast: &mut Forecast, evaluation: &mut Option<WindowExplanation>) {
    for value in [
        &mut forecast.burn_percent_per_hour,
        &mut forecast.sustainable_percent_per_hour,
        &mut forecast.burn_span_seconds,
    ] {
        if value.is_some_and(|number| !number.is_finite()) {
            *value = None;
        }
    }
    if evaluation
        .as_ref()
        .is_some_and(|item| !item.slack.is_finite())
    {
        *evaluation = None;
    }
    if let Some(item) = evaluation
        && item
            .projected_percent
            .is_some_and(|value| !value.is_finite())
    {
        item.projected_percent = None;
    }
}

/// Returns a conservative state-class boundary for a fixed snapshot, not a score guarantee.
fn state_validity(
    state: &str,
    windows: &[&WindowView],
    latches: &[&LatchView],
) -> Result<StateValidity, &'static str> {
    if state == "unknown" {
        return Ok(StateValidity::Unknown);
    }
    if state == "exhausted" && !latches.is_empty() {
        if latches.iter().any(|latch| latch.reset_at.is_none()) {
            return Ok(StateValidity::LatchedNoReset);
        }
        let at = latches
            .iter()
            .filter_map(|latch| latch.reset_at)
            .min_by(f64::total_cmp)
            .filter(|at| at.is_finite())
            .ok_or("internal_error")?;
        return Ok(StateValidity::Until { at });
    }
    if !matches!(state, "known" | "exhausted") || windows.is_empty() {
        return Err("internal_error");
    }
    let mut at = f64::INFINITY;
    for window in windows {
        let valid_until = window
            .valid_until
            .filter(|value| value.is_finite() && *value >= 0.0)
            .ok_or("internal_error")?;
        at = at.min(valid_until);
        if let Some(reset) = window.forecast.reset_at {
            at = at.min(reset);
        }
    }
    if !at.is_finite() {
        return Err("internal_error");
    }
    Ok(StateValidity::Until { at })
}

/// Builds quota-only forecasts and model states without selecting an account or launching work.
/// Rows missing either observation bound are not treated as fresh evidence.
#[cfg(test)]
fn account_view(
    account: &AccountId,
    history: AccountQuotaHistory,
    config: &QuotaConfig,
    at: f64,
    model_filter: Option<&str>,
) -> Result<AccountView, &'static str> {
    account_view_with_plan(account, history, config, at, model_filter, None)
}

/// Builds an account view that also publishes the owner plan price, if any.
fn account_view_with_plan(
    account: &AccountId,
    history: AccountQuotaHistory,
    config: &QuotaConfig,
    at: f64,
    model_filter: Option<&str>,
    plan: Option<&plan::Plan>,
) -> Result<AccountView, &'static str> {
    let observe_only = config.observe_only(account);
    let mut bindings = BTreeSet::new();
    // A normal account drops the bindings of its observe-only aliases; an
    // observe-only account keeps all of its own, for the owner's dashboard only.
    for source in config
        .sources
        .iter()
        .filter(|source| &source.account == account && (observe_only || !source.observe_only))
    {
        for model in &source.models {
            if model_filter.is_none_or(|wanted| wanted == model.id || wanted == model.lane()) {
                bindings.insert((
                    source.provider.clone(),
                    model.id.clone(),
                    model.lane().to_owned(),
                ));
            }
        }
    }
    let lanes: BTreeSet<String> = bindings.iter().map(|(_, _, lane)| lane.clone()).collect();
    let mut pool_latest: BTreeMap<String, f64> = BTreeMap::new();
    for window in &history.windows {
        if let Some(observed) = window.observed_at {
            pool_latest
                .entry(window.lane.clone())
                .and_modify(|latest| *latest = (*latest).max(observed))
                .or_insert(observed);
        }
    }
    let mut groups: BTreeMap<(String, String, String), Vec<StoredWindow>> = BTreeMap::new();
    for window in history.windows {
        groups
            .entry((
                window.lane.clone(),
                window.source.clone(),
                window.window.clone(),
            ))
            .or_default()
            .push(window);
    }
    let mut windows = Vec::with_capacity(groups.len());
    for ((lane, source, name), rows) in groups {
        let latest = rows.first().ok_or("internal_error")?;
        if model_filter.is_some()
            && !lanes
                .iter()
                .any(|model| governs(&latest.models, &lane, model))
        {
            continue;
        }
        let key = Key {
            runtime: account.as_str().to_owned(),
            lane: lane.clone(),
            window: name.clone(),
            target: None,
            source: source.clone(),
        };
        let samples: Vec<Sample> = rows
            .iter()
            .map(|row| Sample {
                key: key.clone(),
                remaining_percent: row.remaining_percent,
                reset_at: row.reset_at,
                observed_at: row.observed_at,
                valid_until: row.valid_until,
            })
            .collect();
        // The ingest contract always supplies both bounds. A legacy or manually
        // altered row without them cannot confirm freshness for API consumers.
        let bounded_samples = match (latest.observed_at, latest.valid_until) {
            (Some(observed), Some(valid))
                if observed.is_finite()
                    && observed >= 0.0
                    && valid.is_finite()
                    && valid >= observed
                    && latest.remaining_percent.is_none_or(|value| {
                        value.is_finite() && (0.0..=100.0).contains(&value)
                    })
                    && latest
                        .reset_at
                        .is_none_or(|value| value.is_finite() && value >= 0.0) =>
            {
                samples.as_slice()
            }
            _ => &[],
        };
        let mut predicted = forecast::forecast(&key, bounded_samples, at);
        // Preserve the source ranker's treatment of an invalid forecast before
        // replacing non-finite derived values with JSON null.
        let mut evaluation = forecast::window_explanation(&predicted, at);
        sanitize_derived(&mut predicted, &mut evaluation);
        windows.push(WindowView {
            runtime: latest.runtime.clone(),
            lane: lane.clone(),
            pool: format!("{}::{lane}", account.as_str()),
            source,
            window: name,
            target: latest.target.clone(),
            models: latest.models.clone(),
            observed_at: latest.observed_at,
            valid_until: latest.valid_until,
            last_remaining_percent: latest.remaining_percent,
            last_reset_at: latest.reset_at,
            forecast: predicted,
            evaluation,
        });
    }
    let latches: Vec<LatchView> = history
        .latches
        .into_iter()
        .filter(|latch| {
            model_filter.is_none()
                || lanes
                    .iter()
                    .any(|model| governs(&latch.models, &latch.lane, model))
        })
        .map(|latch: ExhaustionLatch| LatchView {
            pool: format!("{}::{}", account.as_str(), latch.lane),
            active: latch.reset_at.is_none_or(|reset| reset > at),
            lane: latch.lane,
            source: latch.source,
            window: latch.window,
            observed_at: latch.observed_at,
            reset_at: latch.reset_at,
            models: latch.models,
        })
        .collect();
    if bindings.len() > MAX_VIEW_MODELS
        || bindings.len().saturating_mul(windows.len() + latches.len()) > MAX_VIEW_COMPARISONS
    {
        return Err("response_too_large");
    }
    let claude = claude_subscription(config, account);
    let pace_windows = pace_windows(&windows, &latches, &history.pace_anchors, claude, at);
    let mut pace_bindings = Vec::with_capacity(bindings.len());
    let mut models = Vec::with_capacity(bindings.len());
    for (provider, model, native_model) in bindings {
        let governing: Vec<&WindowView> = windows
            .iter()
            .filter(|window| governs(&window.models, &window.lane, &native_model))
            .collect();
        let mut active: Vec<&LatchView> = latches
            .iter()
            .filter(|latch| latch.active && governs(&latch.models, &latch.lane, &native_model))
            .collect();
        active.sort_by(|left, right| {
            left.pool
                .cmp(&right.pool)
                .then_with(|| left.reset_at.is_none().cmp(&right.reset_at.is_none()))
                .then_with(|| {
                    left.reset_at
                        .unwrap_or(f64::INFINITY)
                        .total_cmp(&right.reset_at.unwrap_or(f64::INFINITY))
                })
                .then_with(|| (&left.source, &left.window).cmp(&(&right.source, &right.window)))
        });
        let mut pools: BTreeSet<String> =
            governing.iter().map(|window| window.pool.clone()).collect();
        pools.extend(active.iter().map(|latch| latch.pool.clone()));
        let unknown =
            governing.is_empty() || governing.iter().any(|window| window.evaluation.is_none());
        let zero_window = governing
            .iter()
            .filter_map(|window| window.evaluation.as_ref().map(|score| (*window, score)))
            .filter(|(_, score)| score.remaining_percent == 0.0)
            .min_by(|(left, a), (right, b)| {
                a.reset_at
                    .is_none()
                    .cmp(&b.reset_at.is_none())
                    .then_with(|| {
                        a.reset_at
                            .unwrap_or(f64::INFINITY)
                            .total_cmp(&b.reset_at.unwrap_or(f64::INFINITY))
                    })
                    .then_with(|| {
                        (&left.lane, &left.window, &left.source).cmp(&(
                            &right.lane,
                            &right.window,
                            &right.source,
                        ))
                    })
            });
        let lowest_slack = governing
            .iter()
            .filter_map(|window| window.evaluation.as_ref().map(|score| (*window, score)))
            .min_by(|(left, a), (right, b)| {
                a.slack
                    .partial_cmp(&b.slack)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.reset_at.is_none().cmp(&b.reset_at.is_none()))
                    .then_with(|| {
                        a.reset_at
                            .unwrap_or(f64::INFINITY)
                            .total_cmp(&b.reset_at.unwrap_or(f64::INFINITY))
                    })
                    .then_with(|| {
                        (&left.lane, &left.window, &left.source).cmp(&(
                            &right.lane,
                            &right.window,
                            &right.source,
                        ))
                    })
            });
        let state = if !active.is_empty() {
            "exhausted"
        } else if unknown {
            "unknown"
        } else if zero_window.is_some() {
            "exhausted"
        } else {
            "known"
        };
        let state_validity = state_validity(state, &governing, &active)?;
        let limiting = match state {
            "exhausted" if active.is_empty() => zero_window,
            "known" => lowest_slack,
            _ => None,
        };
        let quota_score = if state == "known" {
            limiting.map(|(_, score)| 1.0 + score.slack)
        } else {
            None
        };
        let limiting_window = active.first().map(|latch| json!({"pool":latch.pool,"source":latch.source,"window":latch.window}))
            .or_else(|| limiting.map(|(window, _)| json!({"pool":window.pool,"source":window.source,"window":window.window})));
        let matching = match active.first() {
            Some(latch) => governing.iter().copied().find(|window| {
                window.pool == latch.pool
                    && window.source == latch.source
                    && window.window == latch.window
            }),
            None => limiting.map(|(window, _)| window),
        };
        let remaining_percent = matching.and_then(|window| window.forecast.remaining_percent);
        let burn_percent_per_hour =
            matching.and_then(|window| window.forecast.burn_percent_per_hour);
        let reset_at = match active.first() {
            Some(latch) => latch.reset_at,
            None => matching.and_then(|window| window.forecast.reset_at),
        };
        let risk = matching.map_or_else(
            || "unknown".to_owned(),
            |window| window.forecast.risk.clone(),
        );
        let newest_observed_at = pool_latest
            .iter()
            .filter(|(lane, _)| pools.contains(&format!("{}::{lane}", account.as_str())))
            .map(|(_, observed)| *observed)
            .fold(None, |latest: Option<f64>, value| {
                Some(latest.map_or(value, |current| current.max(value)))
            });
        let evidence = if state == "known" || state == "exhausted" {
            "fresh"
        } else if newest_observed_at.is_some() {
            "stale"
        } else {
            "missing"
        };
        let exhausted_until = if state == "exhausted" { reset_at } else { None };
        pace_bindings.push(pace_binding(
            &pace_windows,
            &provider,
            &model,
            &native_model,
            claude,
            newest_observed_at,
        ));
        models.push(ModelView {
            provider,
            model,
            native_model,
            state,
            state_validity,
            quota_score,
            limiting_window,
            remaining_percent,
            burn_percent_per_hour,
            rates: matching.map_or_else(RateEvidence::default, |window| window.forecast.rates),
            reset_at,
            risk,
            evidence,
            newest_observed_at,
            exhausted_until,
            pools: pools.into_iter().collect(),
        });
    }
    let forecasts: Vec<Forecast> = windows
        .iter()
        .map(|window| window.forecast.clone())
        .collect();
    let advice = advice::build_advice(&forecasts);
    let advice_key = advice::advice_key(&advice);
    let identity = published_identity(config.account_title(account), history.identity.as_ref());
    // Only configured sources count: a row of a removed source is not published.
    let probe_failures: Vec<ProbeFailureView> = history
        .probe_failures
        .iter()
        .filter_map(|failure| {
            let source = config.sources.iter().find(|source| {
                &source.account == account
                    && source.source().as_deref() == Some(failure.source.as_str())
            })?;
            Some(ProbeFailureView {
                source: failure.source.clone(),
                code: failure.code.clone(),
                since: failure.since,
                updated_at: failure.updated_at,
                login_hint: source.login_hint.clone(),
            })
        })
        .collect();
    Ok(AccountView {
        reset_credits: history.reset_credits,
        credit_balance: history.credit_balance,
        account: account.as_str().to_owned(),
        models,
        windows,
        latches,
        advice,
        advice_key,
        observe_only,
        plan: plan.map(plan::Plan::exposed),
        label: None,
        identity: identity.clone(),
        probe_failures: probe_failures.clone(),
        pace: PaceAccountView {
            account: account.as_str().to_owned(),
            observe_only,
            plan: plan.map(plan::Plan::exposed),
            label: None,
            identity,
            probe_failures,
            windows: pace_windows,
            bindings: pace_bindings,
        },
    })
}

impl Engine {
    /// Reads one bounded, internally consistent snapshot for the requested configured accounts.
    pub(crate) fn snapshot(
        &self,
        accounts: &[String],
        model_filter: Option<&str>,
    ) -> Result<Value, &'static str> {
        self.snapshot_at(accounts, model_filter, now())
    }

    /// Builds a snapshot at one explicit evaluation clock for deterministic parity checks.
    fn snapshot_at(
        &self,
        accounts: &[String],
        model_filter: Option<&str>,
        at: f64,
    ) -> Result<Value, &'static str> {
        let settings = self.settings.lock().map_err(|_| "internal_error")?;
        self.snapshot_locked(&settings, accounts, model_filter, at)
    }

    /// Ranks every configured provider and model without exposing account identities.
    pub(crate) fn capacity(&self, model_filter: Option<&str>) -> Result<Value, &'static str> {
        self.capacity_at(model_filter, now())
    }

    /// Builds the account-free capacity order from one snapshot and the same configuration.
    fn capacity_at(&self, model_filter: Option<&str>, at: f64) -> Result<Value, &'static str> {
        let settings = self.settings.lock().map_err(|_| "internal_error")?;
        let config = settings.config.agent_config();
        if let Some(wanted) = model_filter
            && !config.sources.iter().any(|source| {
                source
                    .models
                    .iter()
                    .any(|model| wanted == model.id || wanted == model.lane())
            })
        {
            return Err("unknown_model");
        }
        let mut snapshot = self.snapshot_locked(&settings, &[], model_filter, at)?;
        if let Some(accounts) = snapshot["accounts"].as_array_mut() {
            accounts.retain(|account| account["observe_only"] != true);
        }
        let view = crate::capacity::rank(&config, snapshot, at).map_err(|_| "internal_error")?;
        serde_json::to_value(view).map_err(|_| "internal_error")
    }

    /// Reads the versioned pace snapshot: per-account windows and bindings plus the capacity projection.
    pub(crate) fn pace_snapshot(
        &self,
        accounts: &[String],
        model_filter: Option<&str>,
    ) -> Result<Value, &'static str> {
        self.pace_snapshot_at(accounts, model_filter, now())
    }

    /// Builds the pace snapshot at one explicit evaluation clock.
    fn pace_snapshot_at(
        &self,
        accounts: &[String],
        model_filter: Option<&str>,
        at: f64,
    ) -> Result<Value, &'static str> {
        let settings = self.settings.lock().map_err(|_| "internal_error")?;
        let mut collected = self.collect_locked(&settings, accounts, model_filter, at)?;
        collected.apply_priority(at);
        let paces: Vec<&PaceAccountView> = collected.views.iter().map(|view| &view.pace).collect();
        // Observe-only accounts are listed for the owner but kept out of the order.
        let (agent, meta) = collected.agent_paces(self, &settings, at);
        let capacity = pace_view::rank(&settings.config.agent_config(), &agent, meta);
        Ok(
            json!({"schema_version":pace::SCHEMA_VERSION,"pace_policy_version":pace::POLICY_VERSION,
            "source_epoch":self.source_epoch,"revision":collected.revision,
            "config_revision":settings.revision,"priority_revision":capacity.priority_revision,
            "evaluated_at":at,"reevaluate_at":capacity.reevaluate_at,
            "coverage":{"state":collected.coverage,"unobserved":collected.unobserved,
                "last_collection":collected.last_round},
            "accounts":paces,
            "capacity":{"coverage":capacity.coverage,"providers":capacity.providers}}),
        )
    }

    /// Reads the account-free pace capacity order of every configured account.
    pub(crate) fn pace_capacity(&self, model_filter: Option<&str>) -> Result<Value, &'static str> {
        self.pace_capacity_at(model_filter, now())
    }

    /// Builds the pace capacity order at one explicit evaluation clock.
    fn pace_capacity_at(&self, model_filter: Option<&str>, at: f64) -> Result<Value, &'static str> {
        let settings = self.settings.lock().map_err(|_| "internal_error")?;
        let config = settings.config.agent_config();
        if let Some(wanted) = model_filter
            && !config.sources.iter().any(|source| {
                source
                    .models
                    .iter()
                    .any(|model| wanted == model.id || wanted == model.lane())
            })
        {
            return Err("unknown_model");
        }
        let mut collected = self.collect_locked(&settings, &[], model_filter, at)?;
        collected.apply_priority(at);
        let (paces, meta) = collected.agent_paces(self, &settings, at);
        let capacity = pace_view::rank(&config, &paces, meta);
        serde_json::to_value(capacity).map_err(|_| "internal_error")
    }

    /// Builds a snapshot under already locked settings so derived views share one configuration.
    fn snapshot_locked(
        &self,
        settings: &Settings,
        accounts: &[String],
        model_filter: Option<&str>,
        at: f64,
    ) -> Result<Value, &'static str> {
        let collected = self.collect_locked(settings, accounts, model_filter, at)?;
        Ok(
            json!({"schema_version":2,"source_epoch":self.source_epoch,"revision":collected.revision,
            "config_revision":settings.revision,"evaluated_at":at,"accounts":collected.views,
            "coverage":{"state":collected.coverage,"unobserved":collected.unobserved,
                "last_collection":collected.last_round}}),
        )
    }

    /// Reads every requested account once under locked settings, with collection coverage.
    fn collect_locked(
        &self,
        settings: &Settings,
        accounts: &[String],
        model_filter: Option<&str>,
        at: f64,
    ) -> Result<Collected, &'static str> {
        if accounts.len() > 256 {
            return Err("invalid_scope");
        }
        let configured: BTreeSet<AccountId> = settings
            .config
            .sources
            .iter()
            .map(|source| source.account.clone())
            .collect();
        let requested: BTreeSet<AccountId> = if accounts.is_empty() {
            configured.clone()
        } else {
            accounts
                .iter()
                .map(|account| AccountId::from_str(account).map_err(|_| "invalid_scope"))
                .collect::<Result<_, _>>()?
        };
        if !requested.is_subset(&configured) {
            return Err("unknown_account");
        }
        if let Some(wanted) = model_filter
            && !settings.config.sources.iter().any(|source| {
                requested.contains(&source.account)
                    && source
                        .models
                        .iter()
                        .any(|model| wanted == model.id || wanted == model.lane())
            })
        {
            return Err("unknown_model");
        }
        let mut unobserved: Vec<Value> = settings.config.sources.iter()
            .filter(|source| requested.contains(&source.account) && source.limits_source == LimitsSource::None)
            .map(|source| json!({"account":source.account,"provider":source.provider,"reason":"limits_source_none"}))
            .collect();
        let store = self.store.lock().map_err(|_| "internal_error")?;
        let (priority_revision, rules) = store.priority_rules().map_err(|_| "storage_error")?;
        let (_, plans) = store
            .settings::<plan::SetPlan>()
            .map_err(|_| "storage_error")?;
        let (_, labels) = store
            .settings::<label::SetLabel>()
            .map_err(|_| "storage_error")?;
        let mut views = Vec::with_capacity(requested.len());
        let mut revision = None;
        let mut model_count = 0usize;
        let mut window_count = 0usize;
        let mut comparison_count = 0usize;
        for account in &requested {
            let history = store.read_account(account).map_err(|error| match error {
                StoreError::HistoryTooLarge => "history_too_large",
                _ => "storage_error",
            })?;
            if revision.is_some_and(|previous| previous != history.revision) {
                return Err("internal_error");
            }
            revision = Some(history.revision);
            let mut view = account_view_with_plan(
                account,
                history,
                &settings.config,
                at,
                model_filter,
                plans.iter().find(|plan| plan.account == account.as_str()),
            )?;
            view.label = labels
                .iter()
                .find(|label| label.account == account.as_str())
                .map(|label| label.label.clone());
            view.pace.label = view.label.clone();
            model_count = model_count.saturating_add(view.models.len());
            let windows = view.windows.len().saturating_add(view.latches.len());
            window_count = window_count.saturating_add(windows);
            comparison_count =
                comparison_count.saturating_add(view.models.len().saturating_mul(windows));
            if model_count > MAX_VIEW_MODELS
                || window_count > MAX_VIEW_WINDOWS
                || comparison_count > MAX_VIEW_COMPARISONS
            {
                return Err("response_too_large");
            }
            views.push(view);
        }
        let last_round = self
            .last_round
            .lock()
            .map_err(|_| "internal_error")?
            .clone();
        let external = self.external_reports.lock().map_err(|_| "internal_error")?;
        for source in settings.sources.iter().filter(|source| {
            source.execution == ExecutionMode::External && requested.contains(&source.account)
        }) {
            let id = source.source().ok_or("internal_error")?;
            let key = (source.account.as_str().to_owned(), id.clone());
            if external
                .get(&key)
                .is_none_or(|report| report.config_revision != settings.revision)
            {
                unobserved.push(json!({"account":source.account,"provider":source.provider,
                    "source":id,"reason":"external_not_received"}));
            }
        }
        drop(external);
        drop(store);
        let coverage = match &last_round {
            None => "unknown",
            Some(report)
                if report.ok
                    && unobserved.is_empty()
                    && report.config_revision.as_deref() == Some(&settings.revision) =>
            {
                "complete"
            }
            Some(_) => "partial",
        };
        Ok(Collected {
            views,
            revision,
            coverage,
            unobserved,
            last_round,
            priority_revision,
            rules,
        })
    }
}

/// Account views and coverage read at one clock under one configuration.
struct Collected {
    views: Vec<AccountView>,
    revision: Option<i64>,
    coverage: &'static str,
    unobserved: Vec<Value>,
    last_round: Option<RoundReport>,
    /// Priority revision read with the views.
    priority_revision: u64,
    /// Every stored owner rule, expired ones included.
    rules: Vec<priority::Rule>,
}

/// Collection coverage as agents see it. A `partial` state caused only by
/// unobserved observe-only accounts does not concern agents and reads `complete`;
/// any other state, or an unobserved account they can use, is unchanged.
fn agent_coverage<'a>(coverage: &'a str, unobserved: &[Value], hidden: &BTreeSet<&str>) -> &'a str {
    if coverage == "partial"
        && !unobserved.is_empty()
        && unobserved.iter().all(|entry| {
            entry["account"]
                .as_str()
                .is_some_and(|a| hidden.contains(a))
        })
    {
        "complete"
    } else {
        coverage
    }
}

/// The owner rule of one binding at `at`.
///
/// An active model exclusion decides its model with its own expiry; when the
/// provider is excluded as well, the binding stays excluded until the later of
/// the two ends. Otherwise the provider rule applies.
fn binding_rule(
    rules: &[priority::Rule],
    provider: &str,
    model: &str,
    at: f64,
) -> Option<pace::PriorityRule> {
    let find = |model: Option<&str>| {
        rules
            .iter()
            .find(|rule| rule.provider == provider && rule.model.as_deref() == model)
            .and_then(|rule| rule.effective(at))
    };
    let whole = find(None);
    let Some(mut single) = find(Some(model)) else {
        return whole;
    };
    if let Some(whole) = whole
        && whole.excluded
    {
        // A missing end never expires, so it is the later one.
        single.expires_at = whole
            .expires_at
            .zip(single.expires_at)
            .map(|(left, right)| left.max(right));
    }
    Some(single)
}

/// Configured model ids of a provider in declaration order, observe-only sources left out.
fn configured_models<'a>(config: &'a QuotaConfig, provider: &str) -> Vec<&'a str> {
    let mut models: Vec<&str> = Vec::new();
    for source in &config.sources {
        if source.provider != provider || source.observe_only {
            continue;
        }
        for model in &source.models {
            if !models.contains(&model.id.as_str()) {
                models.push(&model.id);
            }
        }
    }
    models
}

impl Collected {
    /// Applies the owner rules active at `at` to every binding decision.
    fn apply_priority(&mut self, at: f64) {
        for view in &mut self.views {
            for binding in &mut view.pace.bindings {
                let rule = binding_rule(&self.rules, &binding.provider, &binding.model, at);
                pace::apply_priority(&mut binding.decision, rule.as_ref());
            }
        }
    }

    /// Pace views and producer facts as agents see them: observe-only accounts are
    /// left out, including their effect on coverage and the re-evaluation bound.
    fn agent_paces(
        &self,
        engine: &Engine,
        settings: &Settings,
        at: f64,
    ) -> (Vec<&PaceAccountView>, pace_view::Meta) {
        let hidden: BTreeSet<&str> = self
            .views
            .iter()
            .filter(|view| view.observe_only)
            .map(|view| view.pace.account.as_str())
            .collect();
        let paces: Vec<&PaceAccountView> = self
            .views
            .iter()
            .filter(|view| !view.observe_only)
            .map(|view| &view.pace)
            .collect();
        let mut meta = self.meta(engine, settings, at);
        meta.coverage = agent_coverage(&meta.coverage, &self.unobserved, &hidden).to_owned();
        (paces, meta)
    }

    /// Producer facts of a pace result built from these views.
    fn meta(&self, engine: &Engine, settings: &Settings, at: f64) -> pace_view::Meta {
        pace_view::Meta {
            source_epoch: engine.source_epoch.clone(),
            revision: self.revision,
            config_revision: settings.revision.clone(),
            evaluated_at: at,
            coverage: self.coverage.to_owned(),
            priority_revision: self.priority_revision,
            priority_expires_at: self
                .rules
                .iter()
                .filter(|rule| rule.active(at))
                .filter_map(|rule| rule.expires_at)
                .min_by(f64::total_cmp),
        }
    }
}
