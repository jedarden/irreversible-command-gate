//! Behavioral coverage for operational telemetry transactions. These tests
//! exercise only simulated records in disposable stores, never live traffic.
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use icg::telemetry::{TelemetryConfig, TelemetryStore, Verdict};

fn record(store: &mut TelemetryStore, session: impl Into<String>, denied: bool) {
    store.record_evaluation_for_rule(
        if denied {
            Verdict::Denied
        } else {
            Verdict::Allowed
        },
        Some("simulated-release".into()),
        Some(session.into()),
        Some("codex-cli"),
        Some("simulated-pack"),
        Some("simulated-rule"),
    );
}

fn sessions(store: &TelemetryStore) -> BTreeSet<&str> {
    store
        .window()
        .records()
        .iter()
        .map(|record| record.session_id.as_deref().expect("simulated session"))
        .collect()
}

#[test]
fn stale_snapshots_preserve_events_counters_and_idempotent_persist() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("telemetry.json");
    // Both writers see the same missing file, then retain stale handles after
    // alternating commits. This is deterministic, with no timing assumptions.
    let mut first = TelemetryStore::load_or_create(path.clone()).unwrap();
    let mut second = TelemetryStore::load_or_create(path.clone()).unwrap();
    record(&mut first, "first", true);
    record(&mut second, "second", false);
    first.persist().unwrap();
    second.persist().unwrap();
    second.persist().unwrap();
    record(&mut first, "third", true);
    first.persist().unwrap();
    first.persist().unwrap();
    let latest = TelemetryStore::load_or_create(path).unwrap();
    assert_eq!(
        sessions(&latest),
        BTreeSet::from(["first", "second", "third"])
    );
    assert_eq!(latest.window().len(), 3);
    let metric = latest.rule_metrics().next().unwrap();
    assert_eq!(metric.match_count, 3);
    assert_eq!(metric.deny_count, 2);
}

#[test]
fn config_health_rollback_and_reset_do_not_replay_stale_snapshots() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("telemetry.json");
    let mut events = TelemetryStore::new(path.clone());
    record(&mut events, "first", false);
    events.persist().unwrap();
    let original_timestamp = events.window().records()[0].timestamp;

    let mut settings = TelemetryStore::load_or_create(path.clone()).unwrap();
    let mut health_writer = settings.clone();
    let mut health = icg::health::HealthState::new();
    health.mark_start();
    health.record_crash(icg::health::CrashRecord::new(
        icg::health::CrashType::OutOfMemory,
    ));
    health_writer.record_health_metrics(&health.compute_metrics());
    health_writer.mark_rollback_performed();
    health_writer.persist().unwrap();

    record(&mut events, "second", true);
    events.record_emergency_bypass("simulated-front-end");
    events.persist().unwrap();
    let rollback_at = health_writer.last_rollback_at();
    settings.set_config(TelemetryConfig {
        window_size: 2,
        ..Default::default()
    });
    settings.persist().unwrap();
    assert_eq!(settings.window().len(), 2);
    assert_eq!(settings.window().records()[0].timestamp, original_timestamp);
    assert_eq!(settings.health().total_crashes, 1);
    assert_eq!(settings.last_rollback_at(), rollback_at);
    assert_eq!(settings.rule_metrics().next().unwrap().match_count, 2);
    assert_eq!(settings.emergency_bypasses().len(), 1);

    // A stale event handle adopts the newly configured retention limit.
    record(&mut events, "third", false);
    events.persist().unwrap();
    assert_eq!(sessions(&events), BTreeSet::from(["second", "third"]));
    assert_eq!(events.health().total_crashes, 1);
    settings.clear();
    settings.persist().unwrap();
    record(&mut events, "after-reset", true);
    events.persist().unwrap();
    assert_eq!(sessions(&events), BTreeSet::from(["after-reset"]));
    assert_eq!(events.rule_metrics().next().unwrap().match_count, 1);
    assert!(events.emergency_bypasses().is_empty());
    assert!(events.last_rollback_at().is_none());
    assert_eq!(events.health().total_crashes, 1);

    settings.set_config(TelemetryConfig {
        window_size: 0,
        ..Default::default()
    });
    settings.persist().unwrap();
    record(&mut events, "discarded-by-zero-window", false);
    events.persist().unwrap();
    assert!(events.window().is_empty());
    assert_eq!(events.rule_metrics().next().unwrap().match_count, 2);
}

#[test]
fn failed_persist_keeps_operations_for_retry_without_overwriting_corruption() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("telemetry.json");
    let mut store = TelemetryStore::new(path.clone());
    record(&mut store, "retry", true);
    std::fs::write(&path, b"invalid JSON").unwrap();
    assert!(store.persist().is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"invalid JSON");
    std::fs::remove_file(&path).unwrap();
    store.persist().unwrap();
    store.persist().unwrap();
    assert_eq!(
        TelemetryStore::load_or_create(path).unwrap().window().len(),
        1
    );
}

const WORKERS: usize = 6;
const STEPS: usize = 25;
const WORKER_DIRECTORY: &str = "ICG_TELEMETRY_TRANSACTION_TEST_DIRECTORY";
const WORKER_INDEX: &str = "ICG_TELEMETRY_TRANSACTION_TEST_INDEX";

fn wait_for(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

// Launch this exact integration-test executable as independent OS processes.
// Each worker deliberately loads its first snapshot before the release file.
#[test]
#[ignore = "subprocess helper; launched by independent_processes_preserve_every_record_and_counter"]
fn telemetry_transaction_process_worker() {
    let directory = PathBuf::from(std::env::var_os(WORKER_DIRECTORY).expect("worker directory"));
    let index = std::env::var(WORKER_INDEX).expect("worker index");
    let mut store = TelemetryStore::load_or_create(directory.join("telemetry.json")).unwrap();
    std::fs::write(directory.join(format!("ready-{index}")), b"ready").unwrap();
    wait_for(&directory.join("release"));
    for step in 0..STEPS {
        record(&mut store, format!("process-{index}-{step}"), step % 2 == 0);
        store.record_emergency_bypass("simulated-front-end");
        store.persist().unwrap();
        // Holding this handle across commits deliberately exercises snapshots
        // that are stale relative to other processes on every iteration.
    }
}

struct Workers(Vec<Child>);
impl Drop for Workers {
    fn drop(&mut self) {
        for child in &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
fn independent_processes_preserve_every_record_and_counter() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("telemetry.json");
    TelemetryStore::new(path.clone()).persist().unwrap();
    let mut workers = Workers(Vec::new());
    for index in 0..WORKERS {
        workers.0.push(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--ignored",
                    "--exact",
                    "telemetry_transaction_process_worker",
                    "--nocapture",
                ])
                .env(WORKER_DIRECTORY, directory.path())
                .env(WORKER_INDEX, index.to_string())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
    }
    for index in 0..WORKERS {
        wait_for(&directory.path().join(format!("ready-{index}")));
    }
    let stop = Arc::new(AtomicBool::new(false));
    let reader_stop = Arc::clone(&stop);
    let reader_path = path.clone();
    let reader = std::thread::spawn(move || {
        let mut reads = 0;
        while !reader_stop.load(Ordering::Relaxed) {
            let document = std::fs::read(&reader_path).unwrap();
            serde_json::from_slice::<TelemetryStore>(&document)
                .expect("every visible snapshot is complete JSON");
            reads += 1;
        }
        reads
    });
    std::fs::write(directory.path().join("release"), b"release").unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    for child in &mut workers.0 {
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success(), "telemetry worker failed: {status}");
                break;
            }
            assert!(Instant::now() < deadline, "telemetry workers timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    stop.store(true, Ordering::Relaxed);
    assert!(reader.join().unwrap() > 0);
    let latest = TelemetryStore::load_or_create(path).unwrap();
    let expected = (0..WORKERS)
        .flat_map(|worker| (0..STEPS).map(move |step| format!("process-{worker}-{step}")))
        .collect::<BTreeSet<_>>();
    assert_eq!(latest.window().len(), WORKERS * STEPS);
    assert_eq!(
        sessions(&latest),
        expected.iter().map(String::as_str).collect()
    );
    let metric = latest.rule_metrics().next().unwrap();
    assert_eq!(metric.match_count, (WORKERS * STEPS) as u64);
    assert_eq!(metric.deny_count, (WORKERS * STEPS.div_ceil(2)) as u64);
    assert_eq!(latest.emergency_bypasses().len(), 100);
}
