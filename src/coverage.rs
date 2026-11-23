use crate::overrides::{diff_overrides, load_override, validate_override, OverrideCoverageDiff};
use crate::rule_pack::{Check, GuardedPattern, Pack, Pattern as RulePattern};
use anyhow::{bail, Context, Result};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// The stable, human-readable coverage-diff report format.
pub const COVERAGE_DIFF_REPORT_FORMAT: &str = "coverage-diff/v1";

/// The complete Layer 1/2 release-integrity result.  Rule-pack coverage and
/// per-repository overrides share one report and one justification gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseIntegrityDiff {
    pub rule_pack: CoverageDiff,
    pub overrides: OverrideCoverageDiff,
}

impl ReleaseIntegrityDiff {
    pub fn has_regressions(&self) -> bool {
        self.rule_pack.has_regressions() || self.overrides.has_regressions()
    }
}

/// Coverage diff result
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CoverageDiff {
    /// IDs are retained as a convenience for callers that only need membership.
    pub removed_guarded_patterns: Vec<String>,
    /// Removed entries include their previous value so the report can show the
    /// exact coverage that disappeared.
    pub removed_guarded_pattern_changes: Vec<PatternChange>,
    /// IDs of guarded patterns newly disabled by the current release.
    pub disabled_guarded_patterns: Vec<String>,
    /// Newly disabled entries include the flag transition for the report.
    pub disabled_guarded_pattern_changes: Vec<PatternChange>,
    pub widened_safe_patterns: Vec<PatternChange>,
    /// Changed checks previously marked destructive. Structural comparison
    /// conservatively requires review rather than guessing language inclusion.
    pub narrowed_guarded_patterns: Vec<PatternChange>,
    /// Behavior changes whose safety cannot be established by structural comparison.
    pub policy_changes: Vec<PatternChange>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatternChange {
    pub pattern_id: String,
    pub previous: String,
    pub current: String,
}

impl CoverageDiff {
    pub fn has_regressions(&self) -> bool {
        !self.removed_guarded_patterns.is_empty()
            || !self.disabled_guarded_patterns.is_empty()
            || !self.widened_safe_patterns.is_empty()
            || !self.narrowed_guarded_patterns.is_empty()
            || !self.policy_changes.is_empty()
    }

    /// Return whether a supplied justification is explicit and non-blank.
    pub fn has_explicit_justification(justification: Option<&str>) -> bool {
        justification.is_some_and(|value| !value.trim().is_empty())
    }
}

/// Render a coverage-diff report for Layer 2 review.
///
/// The report is intentionally Markdown with stable field names. It is easy
/// for a reviewer to scan and remains useful when attached to a CI job or
/// release record. A regression report always includes a visible
/// `justification` field; callers must provide a non-blank value before the
/// release can be approved.
pub fn render_coverage_diff_report(
    previous_path: &Path,
    current_path: &Path,
    diff: &CoverageDiff,
    justification: Option<&str>,
) -> String {
    let mut report = String::new();
    let status = if diff.has_regressions() {
        "regressions_detected"
    } else {
        "no_regressions"
    };
    let justification = match justification.map(str::trim) {
        Some(value) if !value.is_empty() => value,
        _ if diff.has_regressions() => {
            "REQUIRED: provide --justification with the release approval rationale"
        }
        _ => "not required (no coverage regressions detected)",
    };

    writeln!(report, "# Coverage Diff Report").unwrap();
    writeln!(report).unwrap();
    writeln!(report, "format: {COVERAGE_DIFF_REPORT_FORMAT}").unwrap();
    writeln!(report, "previous_manifest: {}", previous_path.display()).unwrap();
    writeln!(report, "current_manifest: {}", current_path.display()).unwrap();
    writeln!(report, "status: {status}").unwrap();
    writeln!(report, "justification: {justification}").unwrap();
    writeln!(report).unwrap();

    writeln!(report, "## Removed guarded_patterns").unwrap();
    if diff.removed_guarded_pattern_changes.is_empty() {
        writeln!(report, "None.").unwrap();
    } else {
        for change in &diff.removed_guarded_pattern_changes {
            write_change(&mut report, change);
        }
    }
    writeln!(report).unwrap();

    writeln!(report, "## Disabled guarded_patterns").unwrap();
    if diff.disabled_guarded_pattern_changes.is_empty() {
        writeln!(report, "None.").unwrap();
    } else {
        for change in &diff.disabled_guarded_pattern_changes {
            write_change(&mut report, change);
        }
    }
    writeln!(report).unwrap();

    writeln!(report, "## Widened safe_patterns").unwrap();
    if diff.widened_safe_patterns.is_empty() {
        writeln!(report, "None.").unwrap();
    } else {
        for change in &diff.widened_safe_patterns {
            write_change(&mut report, change);
        }
    }
    writeln!(report).unwrap();

    writeln!(report, "## Narrowed guarded_patterns (destructive: true)").unwrap();
    if diff.narrowed_guarded_patterns.is_empty() {
        writeln!(report, "None.").unwrap();
    } else {
        for change in &diff.narrowed_guarded_patterns {
            write_change(&mut report, change);
        }
    }
    writeln!(report).unwrap();

    writeln!(report, "## Other policy changes requiring review").unwrap();
    if diff.policy_changes.is_empty() {
        writeln!(report, "None.").unwrap();
    } else {
        for change in &diff.policy_changes {
            write_change(&mut report, change);
        }
    }
    writeln!(report).unwrap();

    if diff.has_regressions() {
        writeln!(
            report,
            "Review action: explicit justification is required before approval."
        )
        .unwrap();
    } else {
        writeln!(
            report,
            "Review action: no coverage regression was detected."
        )
        .unwrap();
    }

    report
}

fn write_change(report: &mut String, change: &PatternChange) {
    writeln!(report, "- pattern_id: {}", change.pattern_id).unwrap();
    writeln!(report, "  previous: {}", change.previous).unwrap();
    writeln!(report, "  current: {}", change.current).unwrap();
}

/// Load a rule pack manifest from a file
pub fn load_rule_pack(path: std::path::PathBuf) -> Result<Pack> {
    crate::rule_pack::load_pack(path)
}

/// Run coverage diff between two rule pack manifests
pub fn run_coverage_diff(
    previous_path: std::path::PathBuf,
    current_path: std::path::PathBuf,
) -> Result<CoverageDiff> {
    if previous_path.is_dir() || current_path.is_dir() {
        let previous = policy_packs(&previous_path)?;
        let current = policy_packs(&current_path)?;
        let mut combined = CoverageDiff::default();
        for (id, pack) in previous {
            let empty = Pack {
                id: id.clone(),
                tool_keywords: pack.tool_keywords.clone(),
                applies_to: pack.applies_to.clone(),
                safe_patterns: Vec::new(),
                guarded_patterns: Vec::new(),
            };
            let mut diff = compare_packs(&pack, current.get(&id).unwrap_or(&empty))?;
            combined
                .removed_guarded_patterns
                .append(&mut diff.removed_guarded_patterns);
            combined
                .removed_guarded_pattern_changes
                .append(&mut diff.removed_guarded_pattern_changes);
            combined
                .disabled_guarded_patterns
                .append(&mut diff.disabled_guarded_patterns);
            combined
                .disabled_guarded_pattern_changes
                .append(&mut diff.disabled_guarded_pattern_changes);
            combined
                .widened_safe_patterns
                .append(&mut diff.widened_safe_patterns);
            combined
                .narrowed_guarded_patterns
                .append(&mut diff.narrowed_guarded_patterns);
            combined.policy_changes.append(&mut diff.policy_changes);
        }
        return Ok(combined);
    }
    let previous = load_rule_pack(previous_path)?;
    let current = load_rule_pack(current_path)?;
    compare_packs(&previous, &current)
}

/// Read modular policy without flattening away pack dispatch and safe-pattern scope.
pub(crate) fn policy_packs(path: &Path) -> Result<BTreeMap<String, Pack>> {
    let mut paths = if path.is_dir() {
        std::fs::read_dir(path)?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<std::io::Result<Vec<_>>>()?
    } else {
        vec![path.to_path_buf()]
    };
    if path.is_dir() {
        paths.retain(|entry| entry.extension().is_some_and(|ext| ext == "json"));
    }
    paths.sort();
    let mut packs = BTreeMap::new();
    for path in paths {
        let pack = load_rule_pack(path.clone())
            .with_context(|| format!("failed to load policy {}", path.display()))?;
        if packs.insert(pack.id.clone(), pack).is_some() {
            bail!("duplicate pack ID in {}", path.display());
        }
    }
    if packs.is_empty() {
        bail!("policy source {} contains no packs", path.display());
    }
    Ok(packs)
}

fn compare_packs(previous: &Pack, current: &Pack) -> Result<CoverageDiff> {
    // Build maps by pattern ID for easy lookup
    let previous_guarded: HashMap<&str, &GuardedPattern> = previous
        .guarded_patterns
        .iter()
        .map(|p| (p.id.as_str(), p))
        .collect();

    let current_guarded: HashMap<&str, &GuardedPattern> = current
        .guarded_patterns
        .iter()
        .map(|p| (p.id.as_str(), p))
        .collect();

    let previous_safe: HashMap<&str, &RulePattern> = previous
        .safe_patterns
        .iter()
        .map(|p| (p.id.as_str(), p))
        .collect();

    let current_safe: HashMap<&str, &RulePattern> = current
        .safe_patterns
        .iter()
        .map(|p| (p.id.as_str(), p))
        .collect();

    // Detect removed guarded patterns
    let previous_ids: HashSet<&str> = previous_guarded.keys().cloned().collect();
    let current_ids: HashSet<&str> = current_guarded.keys().cloned().collect();
    let mut removed: Vec<String> = previous_ids
        .difference(&current_ids)
        .map(|s| s.to_string())
        .collect();
    removed.sort();

    let mut removed_changes: Vec<PatternChange> = removed
        .iter()
        .filter_map(|id| {
            previous_guarded
                .get(id.as_str())
                .map(|pattern| PatternChange {
                    pattern_id: id.clone(),
                    previous: extract_regex(&pattern.check),
                    current: "<removed>".to_string(),
                })
        })
        .collect();
    removed_changes.sort_by(|left, right| left.pattern_id.cmp(&right.pattern_id));

    // Disabling a guarded pattern reduces active coverage just like removing
    // it, so Layer 1/2 must surface the true -> false transition explicitly.
    let mut disabled_guarded = Vec::new();
    for (id, previous_pattern) in &previous_guarded {
        if let Some(current_pattern) = current_guarded.get(id) {
            if previous_pattern.enabled && !current_pattern.enabled {
                disabled_guarded.push(PatternChange {
                    pattern_id: id.to_string(),
                    previous: "true".to_string(),
                    current: "false".to_string(),
                });
            }
        }
    }
    disabled_guarded.sort_by(|left, right| left.pattern_id.cmp(&right.pattern_id));

    // Detect widened safe patterns
    let mut widened_safe = Vec::new();
    for (id, prev_pattern) in &previous_safe {
        if let Some(curr_pattern) = current_safe.get(id) {
            let prev_regex = extract_regex(&prev_pattern.check);
            let curr_regex = extract_regex(&curr_pattern.check);
            if serde_json::to_value(&prev_pattern.check)?
                != serde_json::to_value(&curr_pattern.check)?
            {
                widened_safe.push(PatternChange {
                    pattern_id: id.to_string(),
                    previous: prev_regex,
                    current: curr_regex,
                });
            }
        }
    }
    for (id, pattern) in &current_safe {
        if !previous_safe.contains_key(id) {
            widened_safe.push(PatternChange {
                pattern_id: id.to_string(),
                previous: "<absent>".to_string(),
                current: serde_json::to_string(&pattern.check)?,
            });
        }
    }
    widened_safe.sort_by(|left, right| left.pattern_id.cmp(&right.pattern_id));

    // Detect narrowed guarded_patterns where destructive: true
    let mut narrowed_guarded = Vec::new();
    for (id, prev_pattern) in &previous_guarded {
        if let Some(curr_pattern) = current_guarded.get(id) {
            // Only check patterns marked as destructive
            if prev_pattern.destructive {
                let prev_regex = extract_regex(&prev_pattern.check);
                let curr_regex = extract_regex(&curr_pattern.check);
                if serde_json::to_value(&prev_pattern.check)?
                    != serde_json::to_value(&curr_pattern.check)?
                {
                    narrowed_guarded.push(PatternChange {
                        pattern_id: id.to_string(),
                        previous: prev_regex,
                        current: curr_regex,
                    });
                }
            }
        }
    }
    narrowed_guarded.sort_by(|left, right| left.pattern_id.cmp(&right.pattern_id));

    let mut policy_changes = Vec::new();
    for (field, before, after) in [
        (
            "tool_keywords",
            serde_json::to_value(&previous.tool_keywords)?,
            serde_json::to_value(&current.tool_keywords)?,
        ),
        (
            "applies_to",
            serde_json::to_value(&previous.applies_to)?,
            serde_json::to_value(&current.applies_to)?,
        ),
    ] {
        if before != after {
            policy_changes.push(PatternChange {
                pattern_id: format!("{}:{field}", previous.id),
                previous: before.to_string(),
                current: after.to_string(),
            });
        }
    }
    for (id, before) in &previous_guarded {
        let Some(after) = current_guarded.get(id) else {
            continue;
        };
        let before_behavior = serde_json::json!({
            "check": before.check, "destructive": before.destructive,
            "channel": before.redirect.channel, "rewrite_template": before.redirect.rewrite_template,
        });
        let after_behavior = serde_json::json!({
            "check": after.check, "destructive": after.destructive,
            "channel": after.redirect.channel, "rewrite_template": after.redirect.rewrite_template,
        });
        if before_behavior != after_behavior {
            policy_changes.push(PatternChange {
                pattern_id: id.to_string(),
                previous: before_behavior.to_string(),
                current: after_behavior.to_string(),
            });
        }
    }
    let before_order: Vec<_> = previous
        .guarded_patterns
        .iter()
        .map(|rule| &rule.id)
        .collect();
    let after_order: Vec<_> = current
        .guarded_patterns
        .iter()
        .map(|rule| &rule.id)
        .collect();
    if !after_order.starts_with(&before_order) && before_order != after_order {
        policy_changes.push(PatternChange {
            pattern_id: format!("{}:guarded_order", previous.id),
            previous: serde_json::to_string(&before_order)?,
            current: serde_json::to_string(&after_order)?,
        });
    }
    policy_changes.sort_by(|left, right| left.pattern_id.cmp(&right.pattern_id));

    Ok(CoverageDiff {
        removed_guarded_patterns: removed,
        removed_guarded_pattern_changes: removed_changes,
        disabled_guarded_patterns: disabled_guarded
            .iter()
            .map(|change| change.pattern_id.clone())
            .collect(),
        disabled_guarded_pattern_changes: disabled_guarded,
        widened_safe_patterns: widened_safe,
        narrowed_guarded_patterns: narrowed_guarded,
        policy_changes,
    })
}

/// Run the same coverage gate with an optional per-repository override file.
/// Adding an exemption is a coverage regression; removing one is an
/// informational strengthening.  `None` represents a release without an
/// override file.
pub fn run_release_integrity_diff(
    previous_path: PathBuf,
    current_path: PathBuf,
    previous_override_path: Option<PathBuf>,
    current_override_path: Option<PathBuf>,
) -> Result<ReleaseIntegrityDiff> {
    let rule_pack = run_coverage_diff(previous_path.clone(), current_path.clone())?;
    let previous_packs: Vec<_> = policy_packs(&previous_path)?.into_values().collect();
    let current_packs: Vec<_> = policy_packs(&current_path)?.into_values().collect();
    let previous_override = previous_override_path
        .as_deref()
        .map(load_override)
        .transpose()?;
    let current_override = current_override_path
        .as_deref()
        .map(load_override)
        .transpose()?;

    // Layer 1 validates override structure and rule references as part of the
    // same invocation that computes the coverage diff.  The host performs the
    // second, deploy-side binding against its trusted reference when it loads
    // the artifact.
    if let Some(manifest) = previous_override.as_ref() {
        validate_override(
            manifest,
            &manifest.repository,
            &manifest.release_ref,
            &previous_packs,
        )?;
    }
    if let Some(manifest) = current_override.as_ref() {
        validate_override(
            manifest,
            &manifest.repository,
            &manifest.release_ref,
            &current_packs,
        )?;
    }

    Ok(ReleaseIntegrityDiff {
        rule_pack,
        overrides: diff_overrides(previous_override.as_ref(), current_override.as_ref()),
    })
}

/// Render the combined `coverage-diff/v1` report used by Layer 2 review.
/// The regular rule-pack sections remain unchanged, with override changes
/// added as a first-class coverage section.
pub fn render_release_integrity_report(
    previous_path: &Path,
    current_path: &Path,
    diff: &ReleaseIntegrityDiff,
    justification: Option<&str>,
) -> String {
    let mut report =
        render_coverage_diff_report(previous_path, current_path, &diff.rule_pack, justification);
    if diff.overrides.has_regressions() && !diff.rule_pack.has_regressions() {
        report = report.replace("status: no_regressions", "status: regressions_detected");
        let replacement = match justification.map(str::trim) {
            Some(value) if !value.is_empty() => format!("justification: {value}"),
            _ => "justification: REQUIRED: provide --justification with the release approval rationale".to_string(),
        };
        report = replace_line_starting_with(&report, "justification: ", &replacement);
    }

    let section = render_override_section(&diff.overrides);
    if let Some(index) = report.find("Review action:") {
        report.insert_str(index, &section);
    } else {
        report.push_str(&section);
    }
    if diff.has_regressions() {
        report = report.replace(
            "Review action: no coverage regression was detected.",
            "Review action: explicit justification is required before approval.",
        );
    }
    report
}

fn render_override_section(diff: &OverrideCoverageDiff) -> String {
    let mut section = String::from("## Newly exempted rule IDs\n");
    if diff.newly_exempted_rule_ids.is_empty() {
        section.push_str("None.\n");
    } else {
        for rule_id in &diff.newly_exempted_rule_ids {
            section.push_str(&format!("- rule_id: {rule_id}\n"));
        }
    }
    section.push_str("\n## Removed exemptions (coverage strengthened)\n");
    if diff.removed_exempted_rule_ids.is_empty() {
        section.push_str("None.\n\n");
    } else {
        for rule_id in &diff.removed_exempted_rule_ids {
            section.push_str(&format!("- rule_id: {rule_id}\n"));
        }
        section.push('\n');
    }
    section
}

fn replace_line_starting_with(report: &str, prefix: &str, replacement: &str) -> String {
    report
        .lines()
        .map(|line| {
            if line.starts_with(prefix) {
                replacement
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

/// Extract the regex string from a Check enum
fn extract_regex(check: &Check) -> String {
    match check {
        Check::CommandRegex { regex } => regex.clone(),
        Check::ContentRegex { regex } => regex.clone(),
        Check::Predicate { predicate_name, .. } => predicate_name.clone(),
    }
}

/// Legacy regex heuristic, retained for compatibility. The release coverage
/// gate compares complete checks conservatively and does not use this helper.
/// Check if a pattern has been widened (allows more than before)
///
/// For regex patterns:
/// - A pattern is widened if it becomes less specific
/// - Examples: `.*` is wider than `specific-thing-.*`
/// - We detect this by checking if the new pattern is a superset of the old
pub fn is_pattern_widened(previous: &str, current: &str) -> bool {
    // Simple heuristic: if current is more permissive than previous
    // This is a conservative check - we flag suspicious changes

    // If current contains ".*" and previous doesn't, it's likely widened
    let current_has_wildcard = current.contains(".*") || current.contains(".+");
    let previous_has_wildcard = previous.contains(".*") || previous.contains(".+");

    // If previous didn't have wildcards but current does, likely widened
    if !previous_has_wildcard && current_has_wildcard {
        return true;
    }

    // If current is literally ".*" or similar catch-all, it's widened
    if current == ".*" || current == ".+" || current == ".*?" {
        return previous != ".*" && previous != ".+";
    }

    // Character class relaxation: [abc] -> . or [a-z]
    // This is a simplified check - real implementation would need regex parsing
    let prev_char_class = previous.matches('[').count();
    let curr_char_class = current.matches('[').count();
    if curr_char_class < prev_char_class {
        return true;
    }

    false
}

/// Legacy regex heuristic, retained for compatibility. The release coverage
/// gate compares complete checks conservatively and does not use this helper.
/// Check if a destructive pattern has been narrowed (catches less than before)
///
/// For regex patterns:
/// - A pattern is narrowed if it becomes more specific
/// - Examples: `dangerous-thing-.*` narrowed to `dangerous-thing-specific`
/// - This is dangerous because it might miss new variants
pub fn is_pattern_narrowed(previous: &str, current: &str) -> bool {
    // Reverse logic of widened - we're looking for patterns that became MORE specific

    // If previous had wildcards but current doesn't, it's narrowed
    let previous_has_wildcard = previous.contains(".*") || previous.contains(".+");
    let current_has_wildcard = current.contains(".*") || current.contains(".+");

    if previous_has_wildcard && !current_has_wildcard {
        return true;
    }

    // If previous was catch-all but current isn't, it's narrowed
    if (previous == ".*" || previous == ".+") && current != ".*" && current != ".+" {
        return true;
    }

    // Character class restriction: . -> [abc] or [a-z] -> [ab]
    let prev_char_class = previous.matches('[').count();
    let curr_char_class = current.matches('[').count();
    if curr_char_class > prev_char_class {
        return true;
    }

    // Added constraints (more anchors, more specific literals)
    // If current has more ^ or $ anchors, it's more specific
    let prev_anchors = previous.matches('^').count() + previous.matches('$').count();
    let curr_anchors = current.matches('^').count() + current.matches('$').count();
    if curr_anchors > prev_anchors {
        return true;
    }

    false
}
