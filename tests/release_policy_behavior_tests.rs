//! Behavioral release gates: candidate edits cannot redefine historical coverage.
use icg::regression::{
    generate_release_regression_suite, replay_release_baseline, RegressionSuite,
};
use serde_json::{json, Value};
use std::{fs, path::Path, process::Command};
use tempfile::TempDir;

fn policy() -> Value {
    json!({
        "id": "review", "tool_keywords": ["danger"], "applies_to": ["*.yaml"],
        "safe_patterns": [{"id":"read", "type":"command_regex", "regex":"^danger read$"}],
        "guarded_patterns": [{
            "id":"destroy", "type":"command_regex", "regex":"^danger destroy$",
            "tier":"tier1", "severity":"Critical", "destructive":true,
            "explanation":"Destructive review fixture operation",
            "example_command":"danger destroy",
            "redirect":{"channel":"deny", "reason_template":"Use danger read to inspect first.", "rewrite_template":null}
        }]
    })
}

fn write(path: &Path, policy: &Value) {
    fs::write(path, serde_json::to_vec_pretty(policy).unwrap()).unwrap();
}

fn gate(previous: &Path, current: &Path, justification: bool) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_icg"));
    command.arg("coverage-diff").arg(previous).arg(current);
    if justification {
        command.args(["--justification", "Reviewed this exact fixture mutation."]);
    }
    command.output().unwrap()
}

#[test]
fn policy_weakening_and_uncertain_behavior_changes_require_review() {
    let temp = TempDir::new().unwrap();
    let previous = temp.path().join("previous.json");
    let current = temp.path().join("candidate.json");
    write(&previous, &policy());
    let mutations: Vec<(&str, Value)> = vec![
        (
            "new safe rule",
            json!({"safe_patterns":[{"id":"allow-everything", "type":"command_regex", "regex":".*"}]}),
        ),
        (
            "literal safe change",
            json!({"safe_patterns":[{"id":"read", "type":"command_regex", "regex":"^danger destroy$"}]}),
        ),
        ("dispatch", json!({"tool_keywords":["other-tool"]})),
        ("content scope", json!({"applies_to":["*.txt"]})),
    ];
    for (name, update) in mutations {
        let mut candidate = policy();
        for (key, value) in update.as_object().unwrap() {
            candidate[key] = value.clone();
        }
        write(&current, &candidate);
        let output = gate(&previous, &current, false);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{name}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(
            gate(&previous, &current, true).status.success(),
            "{name} explicit review"
        );
    }
    for (name, update) in [
        (
            "literal narrowing",
            json!({"regex":"^danger destroy-later$"}),
        ),
        ("disabled", json!({"enabled":false})),
        ("destructive flag", json!({"destructive":false})),
        (
            "deny becomes warning",
            json!({"redirect":{"channel":"additional_context", "reason_template":"Use danger read first.", "rewrite_template":null}}),
        ),
        ("check kind", json!({"type":"content_regex"})),
    ] {
        let mut candidate = policy();
        for (key, value) in update.as_object().unwrap() {
            candidate["guarded_patterns"][0][key] = value.clone();
        }
        write(&current, &candidate);
        let output = gate(&previous, &current, false);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{name}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        let report = String::from_utf8(output.stdout).unwrap();
        assert!(
            report.contains("status: regressions_detected")
                && report.contains("justification: REQUIRED")
        );
    }
}

#[test]
fn predicate_data_rewrite_templates_and_order_cannot_change_silently() {
    let temp = TempDir::new().unwrap();
    let previous = temp.path().join("previous.json");
    let current = temp.path().join("candidate.json");
    let mut before = policy();
    before["guarded_patterns"][0]["type"] = json!("predicate");
    before["guarded_patterns"][0]["predicate_name"] = json!("deprecated_command");
    before["guarded_patterns"][0]["data"] = json!({"commands":["danger"]});
    write(&previous, &before);
    let mut after = before.clone();
    after["guarded_patterns"][0]["data"] = json!({"commands":["other"]});
    write(&current, &after);
    assert_eq!(gate(&previous, &current, false).status.code(), Some(2));

    before = policy();
    before["guarded_patterns"][0]["redirect"]["channel"] = json!("updated_input");
    before["guarded_patterns"][0]["redirect"]["rewrite_template"] = json!("danger read");
    write(&previous, &before);
    after = before.clone();
    after["guarded_patterns"][0]["redirect"]["rewrite_template"] = json!("danger destroy");
    write(&current, &after);
    assert_eq!(gate(&previous, &current, false).status.code(), Some(2));

    before["guarded_patterns"]
        .as_array_mut()
        .unwrap()
        .push(policy()["guarded_patterns"][0].clone());
    before["guarded_patterns"][1]["id"] = json!("second");
    write(&previous, &before);
    after = before.clone();
    after["guarded_patterns"].as_array_mut().unwrap().reverse();
    write(&current, &after);
    assert_eq!(gate(&previous, &current, false).status.code(), Some(2));
}

#[test]
fn unchanged_metadata_and_removed_safe_rules_do_not_need_a_waiver() {
    let temp = TempDir::new().unwrap();
    let previous = temp.path().join("previous.json");
    let current = temp.path().join("candidate.json");
    write(&previous, &policy());
    write(&current, &policy());
    assert!(gate(&previous, &current, false).status.success());
    let mut candidate = policy();
    candidate["safe_patterns"] = json!([]);
    candidate["guarded_patterns"][0]["explanation"] = json!("Updated prose only");
    write(&current, &candidate);
    assert!(gate(&previous, &current, false).status.success());
}

#[test]
fn modular_diff_detects_dispatch_changes_hidden_by_a_merged_union() {
    let temp = TempDir::new().unwrap();
    let previous = temp.path().join("previous");
    let current = temp.path().join("current");
    fs::create_dir(&previous).unwrap();
    fs::create_dir(&current).unwrap();
    write(&previous.join("review.json"), &policy());
    let mut other = policy();
    other["id"] = json!("other");
    other["tool_keywords"] = json!(["other-tool"]);
    write(&previous.join("other.json"), &other);
    let mut candidate = policy();
    candidate["tool_keywords"] = json!(["other-tool"]);
    other["tool_keywords"] = json!(["danger"]);
    write(&current.join("review.json"), &candidate);
    write(&current.join("other.json"), &other);
    assert_eq!(gate(&previous, &current, false).status.code(), Some(2));
}

#[test]
fn frozen_cases_survive_candidate_rule_and_example_edits() {
    let temp = TempDir::new().unwrap();
    let previous = temp.path().join("previous.json");
    let current = temp.path().join("candidate.json");
    write(&previous, &policy());
    let baseline = generate_release_regression_suite(&previous).unwrap();
    write(&current, &policy());
    replay_release_baseline(&current, &baseline).unwrap();
    let mut candidate = policy();
    candidate["guarded_patterns"][0]["regex"] = json!("^danger destroy-later$");
    candidate["guarded_patterns"][0]["example_command"] = json!("danger destroy-later");
    write(&current, &candidate);
    // Regenerating solely from edited candidate data passes, but historical replay fails.
    generate_release_regression_suite(&current).unwrap();
    assert!(replay_release_baseline(&current, &baseline).is_err());
    let path = temp.path().join("baseline.json");
    fs::write(&path, baseline.to_json().unwrap()).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_icg"))
        .arg("regression-suite")
        .arg(&current)
        .arg("--release-gate")
        .arg("--baseline")
        .arg(&path)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("release baseline regression"));
}

#[test]
fn shipped_retained_baseline_replays_and_is_preserved_in_next_artifact() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let baseline_path = root.join("tests/regression/release-baseline.json");
    let baseline: RegressionSuite =
        serde_json::from_slice(&fs::read(&baseline_path).unwrap()).unwrap();
    replay_release_baseline(root.join("packs"), &baseline).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_icg"))
        .arg("regression-suite")
        .arg(root.join("packs"))
        .arg("--release-gate")
        .arg("--baseline")
        .arg(baseline_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let next: RegressionSuite = serde_json::from_slice(&output.stdout).unwrap();
    for case in baseline.cases {
        assert!(
            next.cases.contains(&case),
            "lost historical case {}",
            case.pattern_id
        );
    }
}

#[test]
fn a_new_case_with_invalid_content_dispatch_cannot_poison_the_next_baseline() {
    let temp = TempDir::new().unwrap();
    let candidate = temp.path().join("new-content.json");
    let mut pack = policy();
    pack["tool_keywords"] = json!([]);
    pack["applies_to"] = json!(["*.txt"]);
    pack["safe_patterns"] = json!([]);
    pack["guarded_patterns"][0]
        .as_object_mut()
        .unwrap()
        .remove("example_command");
    pack["guarded_patterns"][0]["type"] = json!("content_regex");
    pack["guarded_patterns"][0]["regex"] = json!("review: dangerous");
    pack["guarded_patterns"][0]["example_file_path"] = json!("fixture.yaml");
    pack["guarded_patterns"][0]["example_content"] = json!("review: dangerous");
    write(&candidate, &pack);
    let output = Command::new(env!("CARGO_BIN_EXE_icg"))
        .arg("regression-suite")
        .arg(candidate)
        .arg("--release-gate")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("release baseline regression"));
}
