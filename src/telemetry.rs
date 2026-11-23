//! Rolling evaluation-window telemetry for deny-rate monitoring.
//!
//! This module implements:
//! - Telemetry collection for engine evaluation results
//! - Descriptive population statistics over a configurable evaluation window
//! - Legacy standalone anomaly helpers
//! - Configuration shared with durable poison-pill auto-rollback
//!
//! ## Architecture
//!
//! The telemetry system works in three phases:
//! 1. **Collection**: Engine records evaluation results (allow/deny/warning/rewrite)
//! 2. **Analysis**: Descriptive population statistics calculated over the window
//! 3. **Reaction**: Runtime maps this configuration onto the durable,
//!    release-level poison-pill rollback policy
//!
//! ## Data Flow
//!
//! ```text
//! Engine::evaluate_*()
//!   → Telemetry::record_result()
//!   → TelemetryStore::persist()
//!   → compute_baseline() → telemetry status / monitoring scrape
//!   → StateStore release aggregates → rollback::check_and_rollback()
//! ```
//!
//! ## Configuration
//!
//! - Window size: Number of evaluations to include in baseline (default: 1000)
//! - Spike threshold: Multiplier above baseline that triggers rollback (default: 3.0x)
//! - Minimum samples: Required evaluations before baseline is considered valid (default: 100)
//! - Cooldown: Time between rollback attempts to prevent rollback loops (default: 1 hour)

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Telemetry configuration for baseline calculation and anomaly detection
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryConfig {
    /// Number of evaluations to include in rolling baseline window
    ///
    /// Larger windows = more stable baseline but slower reaction to real changes
    /// Recommended: 500-2000 for production fleets
    pub window_size: usize,

    /// Sigma multiplier for the durable per-release poison-pill baseline
    ///
    /// The runtime maps this to the durable policy's population-standard-
    /// deviation multiplier. It does not make the operational evaluation-window
    /// metrics into an independent rollback signal.
    /// Recommended: 2.5-5.0 depending on tolerance for false positives
    pub spike_threshold: f64,

    /// Minimum samples before baseline is considered valid
    ///
    /// Prevents false positives during cold start or low-traffic periods
    /// Recommended: 50-200
    pub minimum_samples: usize,

    /// Cooldown period between automatic rollbacks
    ///
    /// Prevents rollback loops if the new release also has issues
    /// Recommended: 30 minutes to 2 hours
    pub rollback_cooldown: Duration,

    /// Enable or disable automatic rollback
    ///
    /// When false, anomalies are logged but no rollback occurs (dry-run mode)
    pub auto_rollback_enabled: bool,
}

impl Default for TelemetryConfig {
    fn default() -> Self {
        Self {
            window_size: 1000,
            spike_threshold: 3.0,
            minimum_samples: 100,
            rollback_cooldown: Duration::from_secs(3600), // 1 hour
            auto_rollback_enabled: true,
        }
    }
}

/// Single evaluation result record
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvaluationRecord {
    /// Timestamp when this evaluation occurred
    pub timestamp: DateTime<Utc>,

    /// Result of the evaluation
    pub verdict: Verdict,

    /// Optional release reference for this evaluation
    ///
    /// Links telemetry to specific rule pack release
    pub release_ref: Option<String>,

    /// Optional session ID for cross-invocation correlation
    pub session_id: Option<String>,

    /// Optional harness identifier for the front end that produced this
    /// evaluation.
    ///
    /// This is one of the adapter contract's fixed non-secret slugs
    /// (`claude-code`, `codex-cli`, ... -- see `crate::adapter`), never a
    /// free-form name and never anything derived from the payload. Records
    /// written before the field existed deserialize with `None`. The full
    /// hygiene rules these slugs obey are in
    /// `docs/notes/harness-adapter-contract.md`.
    #[serde(default)]
    pub harness: Option<String>,
}

/// Audit record for an explicit `ICG_DISABLED` activation.
///
/// This intentionally contains no command, arguments, tool input, working
/// directory, or environment values. Emergency commands often carry secrets;
/// retaining only the time and enforcement front end makes the activation
/// auditable without leaking those values into a shared telemetry store.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmergencyBypassEvent {
    pub timestamp: DateTime<Utc>,
    pub front_end: String,
}

const EMERGENCY_BYPASS_EVENT_CAPACITY: usize = 100;

/// Evaluation verdict (matches engine::CheckResult but simpler for serialization)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    /// Operation was allowed
    Allowed,

    /// Operation was denied
    Denied,

    /// Operation was allowed with warning
    Warning,

    /// Operation was rewritten
    Rewrite,
}

impl Verdict {
    /// Check if this verdict represents a deny
    pub fn is_deny(&self) -> bool {
        matches!(self, Verdict::Denied)
    }
}

/// Rolling window of evaluation records with bounded size.
///
/// Each retained evaluation is one equally weighted sampling bucket for the
/// operational baseline. A denied evaluation contributes `1.0`; allowed,
/// warning, and rewrite evaluations contribute `0.0`. The window is bounded
/// by record count, not by elapsed time or release, and the oldest evaluation
/// is evicted when it reaches capacity.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvaluationWindow {
    /// Records in the window, oldest first
    records: Vec<EvaluationRecord>,

    /// Maximum window size
    capacity: usize,
}

/// Durable health counters carried alongside evaluation telemetry.
///
/// Health remains authoritative in `HealthStore`; this copy makes crash and
/// uptime signals available to the same telemetry/status consumers that read
/// deny-rate data.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HealthTelemetry {
    pub total_crashes: u64,
    pub consecutive_clean_runs: u64,
    pub uptime_seconds: f64,
    pub crash_rate: f64,
    pub health_status: crate::health::HealthStatus,
    pub last_crash_at: Option<DateTime<Utc>>,
    pub last_start_at: Option<DateTime<Utc>>,
}

/// Durable counters for rules that produced a non-allowing evaluation.
/// Keeping these counters in telemetry makes rule performance available to a
/// scrape without putting I/O on the evaluation hot path.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RuleEvaluationTelemetry {
    pub pack_id: String,
    pub pattern_id: String,
    pub match_count: u64,
    pub deny_count: u64,
}

impl EvaluationWindow {
    /// Create a new empty window with specified capacity
    pub fn new(capacity: usize) -> Self {
        Self {
            records: Vec::with_capacity(capacity),
            capacity,
        }
    }

    /// Add a record to the window, evicting oldest if at capacity
    pub fn push(&mut self, record: EvaluationRecord) {
        if self.capacity == 0 {
            return;
        }
        let overflow = self.records.len().saturating_sub(self.capacity - 1);
        self.records.drain(..overflow);
        self.records.push(record);
    }

    /// Get all records in the window
    pub fn records(&self) -> &[EvaluationRecord] {
        &self.records
    }

    /// Get number of records in the window
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// Check if window is empty
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// Clear all records from the window
    pub fn clear(&mut self) {
        self.records.clear();
    }
}

/// Rolling baseline statistics
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BaselineStats {
    /// Number of individual evaluation samples in the baseline
    pub sample_count: usize,

    /// Total evaluations in baseline
    pub total_evaluations: usize,

    /// Number of deny verdicts in baseline
    pub deny_count: usize,

    /// Deny rate (deny_count / total_evaluations)
    pub deny_rate: f64,

    /// Mean deny indicator across individual evaluations (equal to deny_rate)
    pub mean: f64,

    /// Population standard deviation of individual deny indicators
    pub std_dev: f64,

    /// Minimum observed individual deny indicator (0.0 or 1.0)
    pub min: f64,

    /// Maximum observed individual deny indicator (0.0 or 1.0)
    pub max: f64,

    /// Timestamp of oldest record in baseline
    pub window_start: Option<DateTime<Utc>>,

    /// Timestamp of newest record in baseline
    pub window_end: Option<DateTime<Utc>>,
}

impl BaselineStats {
    /// Check if baseline has sufficient samples for valid analysis
    pub fn is_valid(&self, minimum_samples: usize) -> bool {
        self.sample_count >= minimum_samples && self.total_evaluations > 0
    }

    /// Calculate upper bound threshold for anomaly detection
    ///
    /// Returns: mean + (std_dev * spike_multiplier)
    pub fn anomaly_threshold(&self, multiplier: f64) -> f64 {
        self.mean + (self.std_dev * multiplier)
    }
}

/// Anomaly detection result
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnomalyReport {
    /// Timestamp when anomaly was detected
    pub detected_at: DateTime<Utc>,

    /// Current deny rate that triggered the anomaly
    pub current_deny_rate: f64,

    /// Baseline statistics at time of detection
    pub baseline: BaselineStats,

    /// Severity of the anomaly (how far above threshold)
    pub severity: AnomalySeverity,

    /// Whether rollback was triggered
    pub rollback_triggered: bool,

    /// Release reference that was rolled back
    pub rolled_back_release: Option<String>,

    /// Previous release reference (what we rolled back to)
    pub previous_release: Option<String>,
}

/// Severity classification for anomalies
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AnomalySeverity {
    /// Minor spike (1-2x above threshold)
    Low,

    /// Moderate spike (2-3x above threshold)
    Medium,

    /// Severe spike (3-5x above threshold)
    High,

    /// Extreme spike (>5x above threshold)
    Critical,
}

impl AnomalySeverity {
    /// Classify severity based on how much the current rate exceeds the threshold
    pub fn from_excess(current_rate: f64, threshold: f64) -> Self {
        if threshold == 0.0 {
            return AnomalySeverity::Low;
        }

        let ratio = current_rate / threshold;

        if ratio < 2.0 {
            AnomalySeverity::Low
        } else if ratio < 3.0 {
            AnomalySeverity::Medium
        } else if ratio < 5.0 {
            AnomalySeverity::High
        } else {
            AnomalySeverity::Critical
        }
    }
}

const DEFAULT_TELEMETRY_PATH: &str = "/var/cache/icg/telemetry.json";

/// Resolve the telemetry store an operational write may use.
///
/// `ICG_TELEMETRY_PATH` always wins: a deployment that names its own sink gets
/// exactly that sink. Otherwise the fallback is the host's live telemetry
/// cache, and a test-driven caller is redirected to a per-process scratch
/// path -- the same guard shape as
/// [`crate::denial_log::operational_log_path`], because `cargo test` on an
/// instrumented host was writing hook evaluation baselines and crash-health
/// snapshots into the live cache (see [`crate::runtime_context`]).
///
/// Every operational telemetry resolution goes through here: the health
/// store's lifecycle sync, emergency-bypass activation, the hook front end's
/// rolling baseline, the wrapper poison-pill configuration load, and the
/// `telemetry status`/`reset`/`configure` subcommands' default resolution.
pub fn operational_store_path() -> PathBuf {
    if let Some(path) = std::env::var_os("ICG_TELEMETRY_PATH").filter(|value| !value.is_empty()) {
        return PathBuf::from(path);
    }
    if let Some(path) = crate::runtime_context::test_operational_path("telemetry.json") {
        return path;
    }
    PathBuf::from(DEFAULT_TELEMETRY_PATH)
}

/// The host's live telemetry cache, which the default fallback documents.
///
/// A test that wants to assert it has not polluted operator data reads this
/// path, not a second copy of the default.
pub fn default_path() -> PathBuf {
    PathBuf::from(DEFAULT_TELEMETRY_PATH)
}

/// Telemetry store: persists evaluation history and loads on startup
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryStore {
    /// Current evaluation window
    window: EvaluationWindow,

    /// Telemetry configuration
    config: TelemetryConfig,

    /// Timestamp of last automatic rollback (for cooldown enforcement)
    last_rollback_at: Option<DateTime<Utc>>,

    /// Most recent durable guard-health snapshot.
    #[serde(default)]
    health: HealthTelemetry,

    /// Bounded-by-pack rule counters for dashboard and alert consumers.
    #[serde(default)]
    rule_metrics: std::collections::BTreeMap<String, RuleEvaluationTelemetry>,

    /// Bounded audit history for explicit operator emergency bypasses.
    #[serde(default)]
    emergency_bypasses: Vec<EmergencyBypassEvent>,

    /// Path to telemetry file on disk
    store_path: PathBuf,

    /// Only this handle's uncommitted changes, never serialized snapshots.
    #[serde(skip)]
    pending: Vec<TelemetryMutation>,
}

#[derive(Debug, Clone)]
enum TelemetryMutation {
    Evaluation(EvaluationRecord),
    RuleMatch {
        pack_id: String,
        pattern_id: String,
        denied: bool,
    },
    Health(HealthTelemetry),
    EmergencyBypass(EmergencyBypassEvent),
    Config(TelemetryConfig),
    RestoreRules(std::collections::BTreeMap<String, RuleEvaluationTelemetry>),
    RestoreBypasses(Vec<EmergencyBypassEvent>),
    Rollback(DateTime<Utc>),
    Clear,
}

impl TelemetryStore {
    /// Create a new telemetry store with default configuration
    pub fn new(store_path: PathBuf) -> Self {
        Self {
            window: EvaluationWindow::new(1000),
            config: TelemetryConfig::default(),
            last_rollback_at: None,
            health: HealthTelemetry::default(),
            rule_metrics: std::collections::BTreeMap::new(),
            emergency_bypasses: Vec::new(),
            store_path,
            pending: Vec::new(),
        }
    }

    /// Return the path used by this store.
    pub fn path(&self) -> &Path {
        &self.store_path
    }

    /// Create telemetry store with custom configuration
    pub fn with_config(store_path: PathBuf, config: TelemetryConfig) -> Self {
        let mut store = Self::new(store_path);
        store.set_config(config);
        store
    }

    /// Change settings while preserving the newest persisted events and health.
    /// Reducing the window keeps the most recently committed evaluations with
    /// their original timestamps. A zero-size window retains no evaluations.
    pub fn set_config(&mut self, config: TelemetryConfig) {
        self.apply_and_queue(TelemetryMutation::Config(config));
    }

    /// Load telemetry from disk, or create new if file doesn't exist
    pub fn load_or_create(path: PathBuf) -> Result<Self> {
        if path.exists() {
            let content = std::fs::read_to_string(&path).with_context(|| {
                format!("Failed to read telemetry store from {}", path.display())
            })?;

            let mut store: TelemetryStore = serde_json::from_str(&content).with_context(|| {
                format!("Failed to parse telemetry store from {}", path.display())
            })?;

            store.store_path = path;
            Ok(store)
        } else {
            // Ensure parent directory exists
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!("Failed to create telemetry directory {}", parent.display())
                })?;
            }

            Ok(Self::new(path))
        }
    }

    /// Commit only this handle's pending operations to the latest disk state.
    ///
    /// Handles may have loaded the same old snapshot. The inter-process lock
    /// covers reading the latest state, replaying local operations, and atomic
    /// replacement, so an unrelated concurrent event or counter is preserved.
    /// Successful commits refresh this handle and drain the pending operations;
    /// repeated persists do not record an evaluation twice. A failed commit
    /// leaves pending operations available for retry.
    pub fn persist(&mut self) -> Result<()> {
        let parent = self
            .store_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent).with_context(|| {
            format!("Failed to create telemetry directory {}", parent.display())
        })?;

        let file_name = self
            .store_path
            .file_name()
            .context("Telemetry path has no file name")?
            .to_string_lossy()
            .into_owned();
        let temp_path = crate::temp_files::temp_path(parent, &file_name, std::process::id());
        let _lock =
            crate::temp_files::WriteLock::acquire(&parent.join(format!(".{file_name}.lock")))?;

        let mut latest = Self::load_or_create(self.store_path.clone())?;
        for operation in &self.pending {
            latest.apply(operation);
        }
        let content =
            serde_json::to_string_pretty(&latest).context("Failed to serialize telemetry store")?;

        std::fs::write(&temp_path, content).with_context(|| {
            format!(
                "Failed to write telemetry temp file {}",
                temp_path.display()
            )
        })?;

        std::fs::rename(&temp_path, &self.store_path).with_context(|| {
            format!(
                "Failed to rename telemetry file to {}",
                self.store_path.display()
            )
        })?;

        // Reclaim temp files from writers that died mid-persist, including
        // the fixed-name temp this store used before it took a lock.
        crate::temp_files::reclaim_orphaned_temp_files(
            parent,
            &crate::temp_files::temp_prefix(&file_name),
        );
        let legacy_temp = self.store_path.with_extension("tmp");
        if legacy_temp != self.store_path {
            std::fs::remove_file(&legacy_temp).ok();
        }

        *self = latest;
        Ok(())
    }

    fn apply_and_queue(&mut self, operation: TelemetryMutation) {
        self.apply(&operation);
        self.pending.push(operation);
    }

    fn apply(&mut self, operation: &TelemetryMutation) {
        match operation {
            TelemetryMutation::Evaluation(record) => self.window.push(record.clone()),
            TelemetryMutation::RuleMatch {
                pack_id,
                pattern_id,
                denied,
            } => {
                let entry = self
                    .rule_metrics
                    .entry(format!("{pack_id}\u{1f}{pattern_id}"))
                    .or_insert_with(|| RuleEvaluationTelemetry {
                        pack_id: pack_id.clone(),
                        pattern_id: pattern_id.clone(),
                        ..Default::default()
                    });
                entry.match_count = entry.match_count.saturating_add(1);
                entry.deny_count = entry.deny_count.saturating_add(u64::from(*denied));
            }
            TelemetryMutation::Health(health) => self.health = health.clone(),
            TelemetryMutation::EmergencyBypass(event) => {
                self.emergency_bypasses.push(event.clone());
                let overflow = self
                    .emergency_bypasses
                    .len()
                    .saturating_sub(EMERGENCY_BYPASS_EVENT_CAPACITY);
                self.emergency_bypasses.drain(..overflow);
            }
            TelemetryMutation::Config(config) => {
                self.config = config.clone();
                self.window.capacity = config.window_size;
                let overflow = self.window.len().saturating_sub(config.window_size);
                self.window.records.drain(..overflow);
            }
            TelemetryMutation::RestoreRules(metrics) => self.rule_metrics = metrics.clone(),
            TelemetryMutation::RestoreBypasses(events) => self.emergency_bypasses = events.clone(),
            TelemetryMutation::Rollback(timestamp) => self.last_rollback_at = Some(*timestamp),
            TelemetryMutation::Clear => {
                self.window.clear();
                self.last_rollback_at = None;
                self.rule_metrics.clear();
                self.emergency_bypasses.clear();
            }
        }
    }

    /// Record an evaluation result
    ///
    /// `harness` is the declaring front end's slug from the adapter contract
    /// (see `crate::adapter::HarnessId::as_slug`), or `None` when the
    /// invocation declared no harness. It is metadata about which wire the
    /// verdict left through -- never payload data.
    pub fn record_evaluation(
        &mut self,
        verdict: Verdict,
        release_ref: Option<String>,
        session_id: Option<String>,
        harness: Option<&str>,
    ) {
        let record = EvaluationRecord {
            timestamp: Utc::now(),
            verdict,
            release_ref,
            session_id,
            harness: harness.map(str::to_string),
        };

        self.apply_and_queue(TelemetryMutation::Evaluation(record));
    }

    /// Record an evaluation and associate it with the rule that matched.
    pub fn record_evaluation_for_rule(
        &mut self,
        verdict: Verdict,
        release_ref: Option<String>,
        session_id: Option<String>,
        harness: Option<&str>,
        pack_id: Option<&str>,
        pattern_id: Option<&str>,
    ) {
        self.record_evaluation(verdict, release_ref, session_id, harness);
        let (Some(pack_id), Some(pattern_id)) = (pack_id, pattern_id) else {
            return;
        };
        self.apply_and_queue(TelemetryMutation::RuleMatch {
            pack_id: pack_id.to_string(),
            pattern_id: pattern_id.to_string(),
            denied: verdict.is_deny(),
        });
    }

    /// Return the persisted per-rule counters for monitoring exporters.
    pub fn rule_metrics(&self) -> impl Iterator<Item = &RuleEvaluationTelemetry> {
        self.rule_metrics.values()
    }

    /// Restore rule counters when a configuration update rebuilds the store.
    pub fn restore_rule_metrics(
        &mut self,
        metrics: impl IntoIterator<Item = RuleEvaluationTelemetry>,
    ) {
        let metrics = metrics
            .into_iter()
            .map(|metric| {
                (
                    format!("{}\u{1f}{}", metric.pack_id, metric.pattern_id),
                    metric,
                )
            })
            .collect();
        self.apply_and_queue(TelemetryMutation::RestoreRules(metrics));
    }

    /// Record an emergency bypass without accepting command or tool-input
    /// data. Keep a bounded history so an exported telemetry file cannot grow
    /// indefinitely if an incident leaves the variable exported.
    pub fn record_emergency_bypass(&mut self, front_end: impl Into<String>) {
        self.apply_and_queue(TelemetryMutation::EmergencyBypass(EmergencyBypassEvent {
            timestamp: Utc::now(),
            front_end: front_end.into(),
        }));
    }

    /// Return the retained emergency-bypass activation audit records.
    pub fn emergency_bypasses(&self) -> &[EmergencyBypassEvent] {
        &self.emergency_bypasses
    }

    /// Preserve emergency-bypass audit records while rebuilding telemetry
    /// during a configuration change.
    pub fn restore_emergency_bypasses(
        &mut self,
        bypasses: impl IntoIterator<Item = EmergencyBypassEvent>,
    ) {
        let mut bypasses = bypasses.into_iter().collect::<Vec<_>>();
        let overflow = bypasses
            .len()
            .saturating_sub(EMERGENCY_BYPASS_EVENT_CAPACITY);
        bypasses.drain(..overflow);
        self.apply_and_queue(TelemetryMutation::RestoreBypasses(bypasses));
    }

    /// Get the current evaluation window
    pub fn window(&self) -> &EvaluationWindow {
        &self.window
    }

    /// Get the telemetry configuration
    pub fn config(&self) -> &TelemetryConfig {
        &self.config
    }

    /// Return the time of the last successful automatic rollback, if any.
    pub fn last_rollback_at(&self) -> Option<DateTime<Utc>> {
        self.last_rollback_at
    }

    /// Return the latest health snapshot copied into telemetry.
    pub fn health(&self) -> &HealthTelemetry {
        &self.health
    }

    /// Record the current durable health metrics in the telemetry store.
    pub fn record_health_metrics(&mut self, metrics: &crate::health::HealthMetrics) {
        self.apply_and_queue(TelemetryMutation::Health(HealthTelemetry {
            total_crashes: metrics.total_crashes as u64,
            consecutive_clean_runs: metrics.consecutive_clean_runs as u64,
            uptime_seconds: metrics
                .current_uptime
                .map(|duration| duration.as_secs_f64())
                .unwrap_or(0.0),
            crash_rate: metrics.crash_rate,
            health_status: metrics.status,
            last_crash_at: metrics.last_crash_at,
            last_start_at: metrics.last_start_at,
        }));
    }

    /// Check if rollback is on cooldown
    pub fn is_rollback_on_cooldown(&self) -> bool {
        if let Some(last_rollback) = self.last_rollback_at {
            let elapsed = Utc::now().signed_duration_since(last_rollback);
            elapsed.to_std().unwrap_or(Duration::ZERO) < self.config.rollback_cooldown
        } else {
            false
        }
    }

    /// Update last rollback timestamp (call after successful rollback)
    pub fn mark_rollback_performed(&mut self) {
        self.apply_and_queue(TelemetryMutation::Rollback(Utc::now()));
    }

    /// Clear all telemetry data (useful for testing or reset)
    pub fn clear(&mut self) {
        self.apply_and_queue(TelemetryMutation::Clear);
    }
}

/// Calculate descriptive population statistics from an evaluation window.
///
/// The operational window is a bounded sequence of individual evaluations,
/// not a sequence of release aggregates or time buckets. Each evaluation is
/// encoded as a deny indicator (`1.0` for [`Verdict::Denied`], `0.0` for every
/// other verdict), and all retained evaluations have equal weight. Therefore
/// `mean` equals `deny_rate`; `std_dev`, `min`, and `max` describe variation in
/// individual outcomes within this exact window.
///
/// These values are descriptive statistics, not a confidence interval or an
/// independent release comparison. Poison-pill rollback uses the durable
/// per-release baseline in `state_store` instead.
pub fn compute_baseline(window: &EvaluationWindow) -> BaselineStats {
    let records = window.records();

    if records.is_empty() {
        return BaselineStats {
            sample_count: 0,
            total_evaluations: 0,
            deny_count: 0,
            deny_rate: 0.0,
            mean: 0.0,
            std_dev: 0.0,
            min: 0.0,
            max: 0.0,
            window_start: None,
            window_end: None,
        };
    }

    let samples = records
        .iter()
        .map(|record| if record.verdict.is_deny() { 1.0 } else { 0.0 })
        .collect::<Vec<_>>();
    let total_evaluations = samples.len();
    let deny_count = samples.iter().filter(|&&sample| sample == 1.0).count();
    let mean = samples.iter().sum::<f64>() / total_evaluations as f64;
    let variance = samples
        .iter()
        .map(|sample| {
            let difference = sample - mean;
            difference * difference
        })
        .sum::<f64>()
        / total_evaluations as f64;
    let min = samples.iter().copied().fold(f64::INFINITY, f64::min);
    let max = samples.iter().copied().fold(f64::NEG_INFINITY, f64::max);

    let window_start = records.first().map(|r| r.timestamp);
    let window_end = records.last().map(|r| r.timestamp);

    BaselineStats {
        sample_count: total_evaluations,
        total_evaluations,
        deny_count,
        deny_rate: mean,
        mean,
        std_dev: variance.sqrt(),
        min,
        max,
        window_start,
        window_end,
    }
}

/// Check if an externally supplied current deny rate exceeds a baseline.
///
/// ICG's runtime rollback path uses the durable per-release implementation in
/// [`crate::rollback::check_and_rollback`]. This helper remains for callers
/// that deliberately supply an independent current rate; the evaluation window
/// passed to [`compute_baseline`] is descriptive telemetry and must not be used
/// as both sides of this comparison.
pub fn check_anomaly(
    current_deny_rate: f64,
    baseline: &BaselineStats,
    config: &TelemetryConfig,
) -> Option<AnomalyReport> {
    // Ensure we have enough baseline data
    if !baseline.is_valid(config.minimum_samples) {
        return None;
    }

    // Calculate anomaly threshold
    let threshold = baseline.anomaly_threshold(config.spike_threshold);

    // Check if current rate exceeds threshold
    if current_deny_rate > threshold {
        let severity = AnomalySeverity::from_excess(current_deny_rate, threshold);

        Some(AnomalyReport {
            detected_at: Utc::now(),
            current_deny_rate,
            baseline: baseline.clone(),
            severity,
            rollback_triggered: false, // Will be set by rollback handler
            rolled_back_release: None,
            previous_release: None,
        })
    } else {
        None
    }
}

/// Rollback handler for automatic trust pointer reversion
///
/// This function handles the automatic rollback when an anomaly is detected:
/// 1. Checks if rollback is enabled and not on cooldown
/// 2. Reads the current and previous trust pointer references
/// 3. Reverts the trust pointer to the previous reference
/// 4. Updates the telemetry store to mark the rollback
///
/// Returns `Ok(Some(report))` if rollback was performed, `Ok(None)` if skipped,
/// or `Err` if the rollback failed.
pub fn handle_rollback(
    store: &mut TelemetryStore,
    trust_store: &crate::trust_pointer::TrustPointerStore,
    anomaly: AnomalyReport,
) -> Result<Option<AnomalyReport>> {
    // Check if auto-rollback is enabled
    if !store.config.auto_rollback_enabled {
        eprintln!("⚠️  Anomaly detected but auto-rollback is disabled (dry-run mode)");
        eprintln!(
            "   Current deny rate: {:.2}%, Baseline: {:.2}%, Threshold: {:.2}%",
            anomaly.current_deny_rate * 100.0,
            anomaly.baseline.mean * 100.0,
            anomaly
                .baseline
                .anomaly_threshold(store.config.spike_threshold)
                * 100.0
        );
        return Ok(None);
    }

    // Check if rollback is on cooldown
    if store.is_rollback_on_cooldown() {
        eprintln!("⚠️  Anomaly detected but rollback is on cooldown");
        eprintln!("   Cooldown period: {:?}", store.config.rollback_cooldown);
        return Ok(None);
    }

    // Get current trust pointer
    let current_pointer = trust_store
        .load()?
        .context("No trust pointer found - cannot perform rollback")?;

    let current_ref = current_pointer.trusted_ref.clone();

    // Get previous reference from trust pointer state
    // We need to read the state store to get the previous ref
    let state_store_path = trust_store
        .path()
        .parent()
        .context("Trust pointer path has no parent")?
        .join("runtime-state.json");

    let previous_ref = if state_store_path.exists() {
        let state_store = crate::state_store::StateStore::new(&state_store_path);

        // Load the session state to get the trust pointer state
        let session_state = state_store.load().with_context(|| {
            format!(
                "Failed to load session state from {}",
                state_store_path.display()
            )
        })?;

        // Get the previous trusted ref from the trust pointer state
        session_state
            .trust_pointer
            .as_ref()
            .and_then(|tp| tp.previous_trusted_ref.clone())
    } else {
        eprintln!("⚠️  No state store found - cannot determine previous ref for rollback");
        None
    };

    let previous_ref =
        previous_ref.context("No previous trust reference available - cannot perform rollback")?;

    // Perform the rollback
    eprintln!("🚨 Performing automatic rollback due to anomaly detection");
    eprintln!(
        "   Current ref: {}, Rolling back to: {}",
        current_ref, previous_ref
    );
    eprintln!("   Severity: {:?}", anomaly.severity);
    eprintln!(
        "   Current deny rate: {:.2}%, Baseline: {:.2}%",
        anomaly.current_deny_rate * 100.0,
        anomaly.baseline.mean * 100.0
    );

    trust_store.set_trusted_ref_with_justification(
        &previous_ref,
        format!(
            "Automatic rollback due to anomaly detection. \
                Previous ref: {} had deny rate {:.2}%, \
                current ref: {} had deny rate {:.2}%. \
                Severity: {:?}",
            current_ref,
            anomaly.baseline.mean * 100.0,
            previous_ref,
            anomaly.current_deny_rate * 100.0,
            anomaly.severity
        ),
    )?;

    // Mark rollback as performed in telemetry store
    store.mark_rollback_performed();

    // Persist the updated telemetry state
    store.persist()?;

    // Return the updated anomaly report
    let mut report = anomaly;
    report.rollback_triggered = true;
    report.rolled_back_release = Some(current_ref);
    report.previous_release = Some(previous_ref.clone());

    eprintln!("✅ Rollback completed successfully");
    eprintln!("   Trust pointer now points to: {}", previous_ref);

    Ok(Some(report))
}

/// Process evaluation results with the legacy standalone anomaly helper.
///
/// ICG's runtime uses `rollback::check_and_rollback` with durable per-release
/// aggregates instead. This helper is only appropriate for a caller that has
/// an independent current rate. It:
/// 1. Computes the current baseline from the telemetry window
/// 2. Calculates the current deny rate
/// 3. Checks for anomalies
/// 4. Triggers rollback if needed
///
/// Returns `Ok(Some(report))` if an anomaly was detected (and possibly handled),
/// `Ok(None)` if no anomaly, or `Err` if processing failed.
pub fn process_evaluation_results(
    store: &mut TelemetryStore,
    trust_store: &crate::trust_pointer::TrustPointerStore,
) -> Result<Option<AnomalyReport>> {
    // Compute baseline from current window
    let baseline = compute_baseline(&store.window);

    // Calculate current deny rate
    let current_deny_rate = baseline.deny_rate;

    // Check for anomaly
    if let Some(anomaly_report) = check_anomaly(current_deny_rate, &baseline, store.config()) {
        // Attempt rollback
        match handle_rollback(store, trust_store, anomaly_report.clone()) {
            Ok(Some(updated_report)) => {
                return Ok(Some(updated_report));
            }
            Ok(None) => {
                // Rollback was skipped (disabled or on cooldown)
                // Still report the anomaly
                return Ok(Some(anomaly_report));
            }
            Err(e) => {
                eprintln!("⚠️  Failed to perform rollback: {}", e);
                // Still report the anomaly even though rollback failed
                return Ok(Some(anomaly_report));
            }
        }
    }

    Ok(None)
}

/// Extension trait to convert engine::CheckResult to telemetry::Verdict
pub trait CheckResultToVerdict {
    fn to_verdict(&self) -> Verdict;
}

impl CheckResultToVerdict for crate::engine::CheckResult {
    fn to_verdict(&self) -> Verdict {
        match self {
            crate::engine::CheckResult::Allowed => Verdict::Allowed,
            crate::engine::CheckResult::Denied { .. } => Verdict::Denied,
            crate::engine::CheckResult::Rewrite { .. } => Verdict::Rewrite,
            crate::engine::CheckResult::Warning { .. } => Verdict::Warning,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_verdict_is_deny() {
        assert!(Verdict::Denied.is_deny());
        assert!(!Verdict::Allowed.is_deny());
        assert!(!Verdict::Warning.is_deny());
        assert!(!Verdict::Rewrite.is_deny());
    }

    #[test]
    fn health_snapshot_round_trips_with_telemetry() {
        let mut telemetry =
            TelemetryStore::new(std::path::PathBuf::from("/tmp/icg-test-telemetry.json"));
        let mut health = crate::health::HealthState::new();
        health.mark_start();
        health.record_crash(crate::health::CrashRecord::new(
            crate::health::CrashType::OutOfMemory,
        ));

        telemetry.record_health_metrics(&health.compute_metrics());
        assert_eq!(telemetry.health().total_crashes, 1);
        assert_eq!(
            telemetry.health().health_status,
            crate::health::HealthStatus::Dead
        );

        let encoded = serde_json::to_string(&telemetry).unwrap();
        let decoded: TelemetryStore = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.health().total_crashes, 1);
        assert_eq!(decoded.health().crash_rate, 1.0);
    }

    #[test]
    fn test_evaluation_window_push_and_capacity() {
        let mut window = EvaluationWindow::new(3);

        window.push(EvaluationRecord {
            timestamp: Utc::now(),
            verdict: Verdict::Allowed,
            release_ref: None,
            session_id: None,
            harness: None,
        });

        assert_eq!(window.len(), 1);

        window.push(EvaluationRecord {
            timestamp: Utc::now(),
            verdict: Verdict::Denied,
            release_ref: None,
            session_id: None,
            harness: None,
        });

        assert_eq!(window.len(), 2);

        // Add two more, should evict oldest to stay at capacity
        window.push(EvaluationRecord {
            timestamp: Utc::now(),
            verdict: Verdict::Allowed,
            release_ref: None,
            session_id: None,
            harness: None,
        });

        window.push(EvaluationRecord {
            timestamp: Utc::now(),
            verdict: Verdict::Allowed,
            release_ref: None,
            session_id: None,
            harness: None,
        });

        assert_eq!(window.len(), 3);
    }

    #[test]
    fn test_baseline_stats_empty_window() {
        let window = EvaluationWindow::new(10);
        let baseline = compute_baseline(&window);

        assert_eq!(baseline.sample_count, 0);
        assert_eq!(baseline.total_evaluations, 0);
        assert_eq!(baseline.deny_count, 0);
        assert_eq!(baseline.deny_rate, 0.0);
        assert_eq!(baseline.mean, 0.0);
        assert_eq!(baseline.std_dev, 0.0);
        assert_eq!(baseline.min, 0.0);
        assert_eq!(baseline.max, 0.0);
    }

    #[test]
    fn test_baseline_stats_with_data() {
        let mut window = EvaluationWindow::new(12);

        for _ in 0..10 {
            window.push(EvaluationRecord {
                timestamp: Utc::now(),
                verdict: Verdict::Allowed,
                release_ref: None,
                session_id: None,
                harness: None,
            });
        }

        for _ in 0..2 {
            window.push(EvaluationRecord {
                timestamp: Utc::now(),
                verdict: Verdict::Denied,
                release_ref: None,
                session_id: None,
                harness: None,
            });
        }

        let baseline = compute_baseline(&window);

        assert_eq!(baseline.total_evaluations, 12);
        assert_eq!(baseline.deny_count, 2);
        assert!((baseline.deny_rate - 0.1667).abs() < 0.01);
        assert!((baseline.mean - baseline.deny_rate).abs() < f64::EPSILON);
        assert!((baseline.std_dev - (5.0_f64.sqrt() / 6.0)).abs() < f64::EPSILON);
        assert_eq!(baseline.min, 0.0);
        assert_eq!(baseline.max, 1.0);
    }

    #[test]
    fn baseline_uses_population_statistics_for_individual_evaluation_samples() {
        let mut window = EvaluationWindow::new(4);
        for verdict in [
            Verdict::Allowed,
            Verdict::Warning,
            Verdict::Rewrite,
            Verdict::Denied,
        ] {
            window.push(EvaluationRecord {
                timestamp: Utc::now(),
                verdict,
                release_ref: None,
                session_id: None,
                harness: None,
            });
        }

        let baseline = compute_baseline(&window);

        assert_eq!(baseline.sample_count, 4);
        assert_eq!(baseline.deny_count, 1);
        assert!((baseline.mean - 0.25).abs() < f64::EPSILON);
        assert!((baseline.std_dev - 3.0_f64.sqrt() / 4.0).abs() < f64::EPSILON);
        assert_eq!(baseline.min, 0.0);
        assert_eq!(baseline.max, 1.0);
    }

    #[test]
    fn baseline_reflects_the_bounded_retained_window() {
        let mut window = EvaluationWindow::new(2);
        for verdict in [Verdict::Denied, Verdict::Allowed, Verdict::Allowed] {
            window.push(EvaluationRecord {
                timestamp: Utc::now(),
                verdict,
                release_ref: None,
                session_id: None,
                harness: None,
            });
        }

        let baseline = compute_baseline(&window);

        assert_eq!(baseline.sample_count, 2);
        assert_eq!(baseline.deny_count, 0);
        assert_eq!(baseline.mean, 0.0);
        assert_eq!(baseline.std_dev, 0.0);
        assert_eq!(baseline.min, 0.0);
        assert_eq!(baseline.max, 0.0);
    }

    #[test]
    fn test_baseline_stats_validity() {
        let config = TelemetryConfig {
            minimum_samples: 10,
            ..Default::default()
        };

        let mut window = EvaluationWindow::new(100);

        // Add fewer than minimum_samples
        for _ in 0..5 {
            window.push(EvaluationRecord {
                timestamp: Utc::now(),
                verdict: Verdict::Allowed,
                release_ref: None,
                session_id: None,
                harness: None,
            });
        }

        let baseline = compute_baseline(&window);
        assert!(!baseline.is_valid(config.minimum_samples));

        // Add more samples
        for _ in 0..10 {
            window.push(EvaluationRecord {
                timestamp: Utc::now(),
                verdict: Verdict::Allowed,
                release_ref: None,
                session_id: None,
                harness: None,
            });
        }

        let baseline = compute_baseline(&window);
        assert!(baseline.is_valid(config.minimum_samples));
    }

    #[test]
    fn test_anomaly_detection() {
        let config = TelemetryConfig {
            minimum_samples: 10,
            spike_threshold: 3.0,
            ..Default::default()
        };

        let mut window = EvaluationWindow::new(100);

        // Build baseline with 1% deny rate
        for i in 0..20 {
            window.push(EvaluationRecord {
                timestamp: Utc::now(),
                verdict: if i % 100 == 0 {
                    Verdict::Denied
                } else {
                    Verdict::Allowed
                },
                release_ref: None,
                session_id: None,
                harness: None,
            });
        }

        let baseline = compute_baseline(&window);

        // Current rate at 1% should not trigger anomaly
        let anomaly = check_anomaly(0.01, &baseline, &config);
        assert!(anomaly.is_none());

        // A 100% current rate exceeds the real population-variance threshold.
        let anomaly = check_anomaly(1.0, &baseline, &config);
        assert!(anomaly.is_some());

        let report = anomaly.unwrap();
        assert_eq!(report.current_deny_rate, 1.0);
        assert!(!report.rollback_triggered);
    }

    #[test]
    fn test_anomaly_severity_classification() {
        // Low severity: just above threshold
        let severity = AnomalySeverity::from_excess(0.04, 0.03);
        assert_eq!(severity, AnomalySeverity::Low);

        // Medium severity: 2x threshold
        let severity = AnomalySeverity::from_excess(0.06, 0.03);
        assert_eq!(severity, AnomalySeverity::Medium);

        // High severity: 4x threshold
        let severity = AnomalySeverity::from_excess(0.12, 0.03);
        assert_eq!(severity, AnomalySeverity::High);

        // Critical severity: >5x threshold
        let severity = AnomalySeverity::from_excess(0.20, 0.03);
        assert_eq!(severity, AnomalySeverity::Critical);
    }

    #[test]
    fn test_telemetry_store_persistence_roundtrip() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let store_path = temp_dir.path().join("telemetry.json");

        let mut store = TelemetryStore::new(store_path.clone());

        // Record some evaluations
        for i in 0..5 {
            store.record_evaluation(
                if i % 2 == 0 {
                    Verdict::Allowed
                } else {
                    Verdict::Denied
                },
                Some("v1.0.0".to_string()),
                Some("session-123".to_string()),
                None,
            );
        }

        // Persist to disk
        store.persist()?;

        // Load from disk
        let loaded_store = TelemetryStore::load_or_create(store_path)?;

        assert_eq!(loaded_store.window().len(), 5);

        Ok(())
    }

    #[test]
    fn concurrent_persists_produce_a_parseable_store() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let store_path = temp_dir.path().join("telemetry.json");

        // The hook runs this persist on every tool call across many agent
        // processes; writers must serialize instead of tearing each other's
        // temp file. Threads with separate open file descriptions exercise
        // the same flock exclusion real processes get.
        let mut workers = Vec::new();
        for index in 0..8 {
            let store_path = store_path.clone();
            workers.push(std::thread::spawn(move || -> Result<()> {
                for step in 0..25 {
                    let mut store = TelemetryStore::load_or_create(store_path.clone())?;
                    store.record_evaluation(
                        if step % 2 == 0 {
                            Verdict::Allowed
                        } else {
                            Verdict::Denied
                        },
                        Some("v1.0.0".to_string()),
                        Some(format!("session-{index}")),
                        None,
                    );
                    store.persist()?;
                }
                Ok(())
            }));
        }
        for worker in workers {
            worker.join().expect("worker panicked")?;
        }

        // Atomic replacement also preserves every committed evaluation.
        let loaded = TelemetryStore::load_or_create(store_path)?;
        assert_eq!(loaded.window().len(), 8 * 25);
        Ok(())
    }

    #[test]
    fn persist_reclaims_orphaned_and_legacy_temp_files() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let store_path = temp_dir.path().join("telemetry.json");

        // Orphans from dead pid-suffixed writers, plus the fixed-name temp
        // this store used before it took a lock.
        std::fs::write(
            temp_dir.path().join(".telemetry.json.tmp-999999"),
            b"orphan",
        )?;
        std::fs::write(temp_dir.path().join("telemetry.tmp"), b"legacy")?;

        let mut store = TelemetryStore::new(store_path.clone());
        store.record_evaluation(Verdict::Allowed, None, None, None);
        store.persist()?;

        assert!(!temp_dir.path().join(".telemetry.json.tmp-999999").exists());
        assert!(!temp_dir.path().join("telemetry.tmp").exists());
        // The store itself survives and parses.
        assert_eq!(
            TelemetryStore::load_or_create(store_path)?.window().len(),
            1
        );
        Ok(())
    }
}
