//! Documentation/CLI consistency assertions.
//!
//! The 2026-08-25 plan/artifact audit found systematic drift between the
//! docs and the shipped surface: phase checkboxes left open after their
//! beads closed, `bf` described as canonical after the bead-rs cutover,
//! troubleshooting claiming the PATH-wrapper was unimplemented, and the
//! `icg install` help naming a default directory the code no longer uses.
//! These tests pin the reconciled state so each class of drift fails a
//! build instead of silently recurring.
//!
//! The 2026-09 reconciliations extended that to plan.md's claims about
//! things outside the source tree -- shipped tags/releases and the open/
//! closed state of the beads the plan names. Those checks live at the end
//! of this file and read the committed ground truth those reconciliations
//! cite: `docs/notes/shipped-releases-inventory.md` and the git-tracked
//! `.beads/checkpoint/` snapshot.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Every document an operator or pack author is pointed at from the README,
/// the docs index, or the onboarding path.
///
/// The 2026-08-25 audit reconciled only `quick-start.md` and wrote its guards
/// to match, so the same fictions survived untouched in the docs a newcomer
/// actually reads first. The guards take the whole set now.
const OPERATOR_FACING_DOCS: [&str; 10] = [
    "docs/quick-start.md",
    "docs/onboarding-guide.md",
    "docs/examples/README.md",
    "docs/operators/README.md",
    "docs/operators/training-manual.md",
    "docs/operators/deny-messages.md",
    "docs/operators/deployment-guide.md",
    "docs/operators/troubleshooting.md",
    "docs/operators/migration-from-org-rule-guard.md",
    "docs/developers/README.md",
];

/// The checkout this run audits.
///
/// `env!("CARGO_MANIFEST_DIR")` is baked in at compile time, and the cargo
/// wrapper pins one target directory per repo (`/build/<repo>`, the
/// wrapper-enforced policy AGENTS.md states) that *every* checkout of this
/// repo shares, so cargo reuses a test binary built by a *different*
/// checkout whenever its fingerprint looks fresh -- no `CARGO_TARGET_DIR`
/// export moves it, the wrapper overrides that too. The baked path then
/// names some other tree -- a deleted gate extraction or
/// a trial replay of an old commit -- and every doc/checkpoint read below
/// silently audits *that* tree. Seen live 2026-09-17: a reused binary read a
/// pre-reconciliation plan.md and failed its own guard. cargo runs test
/// binaries with the package root as the working directory, so prefer the
/// runtime cwd; fall back to the baked path only when it does not name a
/// checkout (the binary invoked by hand from an unrelated directory).
fn audited_checkout() -> PathBuf {
    if let Ok(cwd) = std::env::current_dir() {
        if cwd.join("Cargo.toml").exists() {
            return cwd;
        }
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn repo_relative(relative: &str) -> String {
    let path = audited_checkout().join(relative);
    fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("should read {}: {error}", path.display()))
}

fn install_help() -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_icg"))
        .args(["install", "--help"])
        .output()
        .expect("icg install --help should run");
    assert!(output.status.success(), "icg install --help should succeed");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn install_help_names_the_real_default_directory() {
    let help = install_help();

    assert!(
        help.contains(icg::documented_commands::DEFAULT_WRAPPER_INSTALL_DIR),
        "install help should name the actual default directory {}: {help}",
        icg::documented_commands::DEFAULT_WRAPPER_INSTALL_DIR
    );
    assert!(
        !help.contains("~/.local/bin"),
        "install help must not claim the pre-2026-08-22 user-writable \
         ~/.local/bin default (irrevers-6716fd2b moved it): {help}"
    );
}

#[test]
fn install_default_directory_is_root_owned_not_user_writable() {
    // The security-relevant half of the same claim: run_install's default
    // must stay a root-owned system path so the guarded agent cannot
    // replace the wrapper with its own binary.
    assert_eq!(
        icg::documented_commands::DEFAULT_WRAPPER_INSTALL_DIR,
        "/usr/local/bin"
    );
}

#[test]
fn troubleshooting_does_not_claim_the_wrapper_is_unimplemented() {
    let doc = repo_relative("docs/operators/troubleshooting.md");

    assert!(
        !doc.contains("subcommand is not implemented"),
        "troubleshooting.md must not claim the PATH-wrapper is unimplemented: \
         argv[0] dispatch shipped (irrevers-94eb1300, wrapper_deny_tests.rs)"
    );
    assert!(
        doc.contains("PATH wrapper and absolute paths"),
        "troubleshooting.md should keep its section describing the shipped \
         wrapper behavior"
    );
}

#[test]
fn troubleshooting_direct_tests_target_the_production_pack_directory() {
    let doc = repo_relative("docs/operators/troubleshooting.md");

    assert!(
        doc.contains("/etc/icg/packs"),
        "troubleshooting.md should reference the modular production pack \
         directory (the hook's directory-first default since 34bed52)"
    );
    assert!(
        !doc.contains("--rule-pack /etc/icg/rule-pack.json"),
        "troubleshooting.md direct-test examples should not point at the \
         legacy single-file artifact as the primary path"
    );
}

#[test]
fn troubleshooting_updater_sections_match_the_archive_deploying_updater() {
    let doc = repo_relative("docs/operators/troubleshooting.md");

    // `icg update` deploys the modular archive (409ca42): exact asset name,
    // --pack-dir activation directory, packs.previous rollback sibling.
    assert!(
        doc.contains("icg-packs.tar.gz"),
        "troubleshooting.md should name the updater's exact required asset"
    );
    assert!(
        doc.contains("packs.previous"),
        "troubleshooting.md rollback guidance should use the updater's \
         packs.previous sibling, not the legacy single-file restore"
    );
}

#[test]
fn plan_phase_checkboxes_reflect_closed_phase_beads() {
    let plan = repo_relative("docs/plan/plan.md");

    let open_phases: Vec<&str> = plan
        .lines()
        .filter(|line| line.starts_with("- [ ] **Phase"))
        .collect();
    assert!(
        open_phases.is_empty(),
        "plan.md still marks phases incomplete whose beads are closed: {open_phases:?}"
    );

    for phase in 0..=5 {
        assert!(
            plan.contains(&format!("- [x] **Phase {phase} ")),
            "plan.md should mark Phase {phase} complete with its \
             reconciliation note"
        );
    }
}

#[test]
fn plan_does_not_describe_bf_as_the_canonical_bead_cli() {
    let plan = repo_relative("docs/plan/plan.md");

    // The bf -> bead-rs cutover happened 2026-08-14; these exact stale
    // phrasings are what the audit found.
    for stale in [
        "`bf` (bead-forge) is currently canonical",
        "`bf` is currently canonical and `br` is deprecated",
        "`bf`'s `sync --flush-only` flag today",
        "Deny `bf sync --flush-only`",
        "Deny `bf doctor --repair`",
    ] {
        assert!(
            !plan.contains(stale),
            "plan.md still contains pre-cutover phrasing {stale:?}"
        );
    }

    assert!(
        plan.contains("Deny `bead sync flush-only`"),
        "plan.md Phase 2 should state the shipped rule in bead-rs syntax"
    );
}

#[test]
fn misc_pack_data_matches_the_documented_post_cutover_state() {
    let pack: serde_json::Value =
        serde_json::from_str(&repo_relative("packs/misc.json")).expect("misc pack parses");
    let rule = pack["guarded_patterns"]
        .as_array()
        .expect("guarded_patterns array")
        .iter()
        .find(|pattern| pattern["id"] == "deprecated-bead-cli")
        .expect("deprecated-bead-cli rule present");
    // The shipped manifest flattens check fields into the pattern object
    // (type/predicate_name/data as siblings of id), not under a "check" key.
    let data = &rule["data"];

    assert_eq!(data["currently_canonical"], "bead");
    assert_eq!(data["deprecated"], serde_json::json!(["bf", "br"]));
}

fn quick_start() -> String {
    repo_relative("docs/quick-start.md")
}

#[test]
fn quick_start_describes_the_kubectl_pack_as_it_ships() {
    let doc = quick_start();

    // The 2026-08-25 audit found these fictional kubectl claims in the wild.
    // The real pack (ADR-001, 2026-09-19) uses different ids, so they must
    // stay absent.
    for stale in ["kubectl delete pvc", "kubectl-delete-pvc", "**Kubernetes**"] {
        assert!(
            !doc.contains(stale),
            "quick-start.md still cites the fictional kubectl claim {stale:?}"
        );
    }

    // The pack is blanket; ArgoCD-aware narrowing is still not attempted,
    // and operators need to know the org hook denies the same commands
    // during coexistence.
    assert!(
        doc.contains("ArgoCD-aware kubectl scoping"),
        "quick-start.md should say the kubectl pack is blanket, not ArgoCD-aware"
    );
    assert!(
        doc.contains("org-rule-guard.py"),
        "quick-start.md should name org-rule-guard.py as the coexisting hook"
    );
}

#[test]
fn quick_start_pack_inventory_matches_the_shipped_packs() {
    let doc = quick_start();

    let packs_dir = audited_checkout().join("packs");
    let mut shipped_ids: Vec<String> = fs::read_dir(&packs_dir)
        .unwrap_or_else(|error| panic!("should read {}: {error}", packs_dir.display()))
        .filter_map(|entry| {
            let path = entry.expect("directory entry").path();
            if path.extension().and_then(|ext| ext.to_str()) == Some("json") {
                Some(path.file_stem()?.to_string_lossy().into_owned())
            } else {
                None
            }
        })
        .collect();
    assert!(
        !shipped_ids.is_empty(),
        "packs/ directory should not be empty"
    );
    shipped_ids.sort();

    for id in &shipped_ids {
        assert!(
            doc.contains(&format!("`{id}`")),
            "quick-start.md should list the shipped pack `{id}` in its \
             coverage inventory"
        );
    }

    // Fictional inventories the audit found: a "vault" pack id and pattern
    // counts that never existed. The OpenBao pack's id is `openbao`.
    for stale in [
        "vault (",
        "Pack: vault",
        "vault-kv-destroy",
        "(12 patterns)",
    ] {
        assert!(
            !doc.contains(stale),
            "quick-start.md still cites the fictional inventory {stale:?}"
        );
    }
}

#[test]
fn quick_start_documents_the_real_claude_code_hook_contract() {
    let doc = quick_start();

    // The documented contract (deployment-guide.md) is a matcher-array
    // PreToolUse hook in ~/.claude/settings.json invoking `icg hook` by
    // absolute path. The old `~/.config/claude-code` command/args object is
    // not a shape any harness reads.
    assert!(
        doc.contains("~/.claude/settings.json"),
        "quick-start.md should configure the hook in ~/.claude/settings.json"
    );
    assert!(
        doc.contains("\"matcher\": \"Bash|Write|Edit\""),
        "quick-start.md should use the matcher-array hook shape"
    );
    assert!(
        doc.contains("/usr/local/bin/icg hook"),
        "quick-start.md should invoke the hook by absolute path"
    );
    for stale in ["~/.config/claude-code", "\"args\": [\"hook\"]"] {
        assert!(
            !doc.contains(stale),
            "quick-start.md still shows the bogus {stale:?} hook shape"
        );
    }
}

#[test]
fn quick_start_is_a_single_coherent_guide() {
    let doc = quick_start();

    // The pre-rewrite file carried both a "Version 2.0" and a "Version 1.0"
    // half with duplicated Common Tasks / Quick Reference / Support
    // sections. One doc, one footer.
    assert_eq!(
        doc.matches("Quick Start Guide Version").count(),
        1,
        "quick-start.md should have exactly one version footer, not the \
         duplicated v1/v2 halves"
    );
    for heading in ["## Common Tasks", "## Quick Reference", "## Support"] {
        assert_eq!(
            doc.matches(heading).count(),
            1,
            "quick-start.md should contain {heading} exactly once"
        );
    }
}

/// Every guarded pattern that ships must appear by id in quick-start's
/// coverage table, and the table's per-pack count must match the pack file.
///
/// The weaker `quick_start_pack_inventory_matches_the_shipped_packs` check
/// only asserts pack *ids*, which is how `git-credential-fill-bare-stdout`
/// shipped (2026-08-27) as a Critical rule that no operator-facing doc
/// mentioned, while the table still claimed the git pack had three patterns.
#[test]
fn quick_start_coverage_table_matches_every_shipped_pattern() {
    let doc = quick_start();
    let packs_dir = audited_checkout().join("packs");

    let mut entries: Vec<_> = fs::read_dir(&packs_dir)
        .unwrap_or_else(|error| panic!("should read {}: {error}", packs_dir.display()))
        .map(|entry| entry.expect("directory entry").path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
        .collect();
    entries.sort();
    assert!(!entries.is_empty(), "packs/ directory should not be empty");

    for path in entries {
        let pack: serde_json::Value = serde_json::from_str(&fs::read_to_string(&path).unwrap())
            .unwrap_or_else(|error| panic!("{} should be valid JSON: {error}", path.display()));
        let pack_id = pack["id"].as_str().expect("pack should carry an id");
        let patterns = pack["guarded_patterns"]
            .as_array()
            .expect("pack should carry guarded_patterns");

        for pattern in patterns {
            let pattern_id = pattern["id"].as_str().expect("pattern should carry an id");
            assert!(
                doc.contains(pattern_id),
                "quick-start.md's coverage table omits the shipped pattern \
                 `{pattern_id}` from pack `{pack_id}` -- a rule nobody can \
                 read about is a rule operators will report as a false positive"
            );
        }

        // The table's count column and the `icg coverage --list` transcript
        // both state a per-pack number; neither may drift from the pack file.
        let count = patterns.len();
        assert!(
            doc.contains(&format!("| `{pack_id}` | {count} |")),
            "quick-start.md's coverage table should say pack `{pack_id}` has \
             {count} patterns"
        );
        assert!(
            doc.contains(&format!("pack {pack_id} ({count} patterns)")),
            "quick-start.md's `icg coverage --list` transcript should show \
             `pack {pack_id} ({count} patterns)`"
        );
    }
}

/// Counts spelled out in doc prose ("Eleven rule packs", "Twelve worked
/// scenarios"); extend this as either fleet grows. A count with no arm fails
/// loudly instead of letting a doc drift silently past it.
fn count_word(count: usize) -> &'static str {
    match count {
        10 => "Ten",
        11 => "Eleven",
        12 => "Twelve",
        13 => "Thirteen",
        _ => panic!("extend count_word() for a count of {count}"),
    }
}

/// The README's "What ships today" inventory must agree with packs/*.json.
///
/// quick-start's coverage table has been pinned to the shipped packs since
/// the 2026-08-25 audit; the README had no equivalent guard, so the kubectl
/// pack (ADR-001, 2026-09-19) shipped while the README went on saying "Ten
/// rule packs, 26 guarded patterns, 18 safe patterns" with no kubectl row
/// -- found 2026-09-23, four days later (bead `irrevers-705a39ac`).
#[test]
fn readme_what_ships_today_matches_the_shipped_packs() {
    let doc = repo_relative("README.md");
    let start = doc
        .find("## What ships today")
        .expect("README should keep its 'What ships today' section");
    let section = doc[start..]
        .split("\n## ")
        .next()
        .expect("the section heading is non-empty");

    let packs_dir = audited_checkout().join("packs");
    let mut guarded = 0usize;
    let mut safe = 0usize;
    let mut ids: Vec<String> = Vec::new();
    for entry in fs::read_dir(&packs_dir).expect("packs/ should be readable") {
        let path = entry.expect("entry").path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let pack: serde_json::Value = serde_json::from_str(&fs::read_to_string(&path).unwrap())
            .expect("pack should be valid JSON");
        guarded += pack["guarded_patterns"]
            .as_array()
            .expect("pack should carry guarded_patterns")
            .len();
        safe += pack["safe_patterns"]
            .as_array()
            .expect("pack should carry safe_patterns")
            .len();
        ids.push(
            pack["id"]
                .as_str()
                .expect("pack should carry an id")
                .to_owned(),
        );
    }
    ids.sort();
    assert!(!ids.is_empty(), "packs/ directory should not be empty");

    let claim = format!(
        "{} rule packs, {guarded} guarded patterns, {safe} safe patterns",
        count_word(ids.len())
    );
    assert!(
        section.contains(&claim),
        "README's 'What ships today' should say {claim:?}; it disagrees with \
         packs/*.json"
    );

    for id in &ids {
        assert!(
            section.contains(&format!("`{id}`")),
            "README's 'What ships today' table omits the shipped pack `{id}` \
             -- this is exactly how the kubectl pack shipped while the README \
             still said Ten rule packs"
        );
    }
}

/// README's Project status section must stay free of point-in-time counts.
///
/// It pinned "987 passing tests", "25,800 lines of Rust" and "17
/// dependencies" -- figures that move with almost every PR and had no
/// consistency guard, so they went stale silently: by 2026-09-27 Cargo.toml
/// declared 15 direct dependencies while the README still said 17 (bead
/// `irrevers-de3e75f8`). AGENTS.md's sibling "987" was made
/// count-independent the same week (commit 69e5d15, bead
/// `irrevers-697cd47b`), and the README figures are gone from the prose
/// now. This guard holds the section to that: a test, line or dependency
/// count may only appear here behind a guard that derives it, never as a
/// hand-pinned snapshot.
#[test]
fn readme_project_status_carries_no_point_in_time_counts() {
    let doc = repo_relative("README.md");
    let start = doc
        .find("## Project status")
        .expect("README should keep its 'Project status' section");
    let section = doc[start..]
        .split("\n## ")
        .next()
        .expect("the section heading is non-empty");

    for (pattern, label) in [
        (r"\b\d[\d,]*\s+(passing\s+)?tests\b", "test count"),
        (r"\b\d[\d,]*\s+lines\b", "line count"),
        (r"\b\d+\s+dependencies\b", "dependency count"),
    ] {
        let re = regex::Regex::new(pattern).expect("guard pattern should compile");
        assert!(
            !re.is_match(section),
            "README's Project status section pins a point-in-time {label}; \
             those figures move with almost every PR and drift silently -- \
             keep the wording count-independent"
        );
    }
}

/// The other total-count sentences a new pack invalidates, beside the
/// README's: quick-start's "What Gets Protected" opener, AGENTS.md's
/// coverage transcript, and the operator-facing transcripts that state the
/// count inline -- the `coverage --list` verify one-liner repeated across
/// the install guides, the `pack-manifest --verify` and health-report
/// output, the examples walkthrough header, and quick-start's "should be
/// listed" step. Pinning them means pack number twelve cannot land
/// without every count claim moving with it.
///
/// The count is derived twice: from the packs/ directory and from `icg
/// coverage --list --format json`, the surface AGENTS.md itself points at.
/// A shipped pack that fails to parse drops the loaded count below the
/// file count -- the sentence would be false while a directory-count guard
/// alone still passed.
#[test]
fn doc_pack_count_claims_match_the_shipped_packs() {
    let packs_dir = audited_checkout().join("packs");
    let count = fs::read_dir(&packs_dir)
        .expect("packs/ should be readable")
        .filter(|entry| {
            entry
                .as_ref()
                .expect("entry")
                .path()
                .extension()
                .and_then(|ext| ext.to_str())
                == Some("json")
        })
        .count();
    assert!(count > 0, "packs/ directory should not be empty");

    let output = Command::new(env!("CARGO_BIN_EXE_icg"))
        .args([
            "coverage",
            "--list",
            "--format",
            "json",
            "--pack",
            packs_dir.to_str().expect("packs path should be UTF-8"),
        ])
        .output()
        .expect("icg coverage --list should run");
    assert!(
        output.status.success(),
        "coverage --list --format json should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout)
        .expect("coverage --format json should emit valid JSON");
    assert_eq!(report["format"], "coverage/v2");
    let unreadable = report["unreadable"]
        .as_array()
        .expect("coverage/v1 should carry an unreadable array");
    assert!(
        unreadable.is_empty(),
        "every shipped pack should load; coverage reported unreadable: \
         {unreadable:?}"
    );
    let loaded = report["packs"]
        .as_array()
        .expect("coverage/v1 should carry a packs array")
        .len();
    assert_eq!(
        loaded, count,
        "coverage --list loads {loaded} packs but packs/ holds {count} JSON \
         files -- a shipped pack is not loading"
    );

    let quick = quick_start();
    assert!(
        quick.contains(&format!("{} packs ship today", count_word(count))),
        "quick-start.md's 'What Gets Protected' opener should say {} packs \
         ship today",
        count
    );

    let agents = repo_relative("AGENTS.md");
    assert!(
        agents.contains(&format!("the {count} packs load")),
        "AGENTS.md's coverage --list transcript should say the {count} packs \
         load"
    );

    // The operator-facing transcripts state the count inline, too: the
    // `coverage --list` verify one-liner repeated across the install
    // guides, the `pack-manifest --verify` and health-report output, the
    // examples walkthrough header, and quick-start's "should be listed"
    // step. Digits where the transcript prints digits ("matches manifest
    // (11 packs)"), the spelled-out form where the prose does ("all eleven
    // packs"). Deliberately outside this table: rule-4-parity-gate.md's
    // "ten packs" is pre-kubectl release history, and the examples README's
    // "3 packs loaded" / "5 rule packs" scenario transcripts are fixture
    // worlds held to the wire by tests/operator_scenarios.rs, not claims
    // about packs/.
    let digits = count.to_string();
    let spelled = count_word(count).to_lowercase();
    let one_liner = format!("coverage --list    # all {spelled} packs");
    let transcript_claims: [(&str, Vec<String>); 5] = [
        (
            "docs/quick-start.md",
            vec![
                one_liner.clone(),
                format!("All {spelled} packs should be listed"),
            ],
        ),
        ("docs/onboarding-guide.md", vec![one_liner.clone()]),
        (
            "docs/examples/README.md",
            vec![
                one_liner.clone(),
                format!("... {spelled} packs"),
                format!("matches manifest ({digits} packs)"),
                format!("Output ({spelled} packs):"),
            ],
        ),
        // deployment-guide's health-report contract transcript resolves
        // the checkout's packs alone (ICG_PACK_DIR=packs), so its count is
        // the shipped count, not a host's installed-union count.
        (
            "docs/operators/deployment-guide.md",
            vec![format!("✓ Rule packs: {digits} packs loaded")],
        ),
        (
            "docs/operators/training-manual.md",
            vec![
                one_liner,
                format!("matches manifest ({digits} packs)"),
                format!("Rule packs: {digits} packs loaded"),
                format!("... {spelled} packs"),
            ],
        ),
    ];
    for (path, needles) in &transcript_claims {
        let doc = repo_relative(path);
        for needle in needles {
            assert!(
                doc.contains(needle.as_str()),
                "{path} states a pack count that disagrees with packs/*.json \
                 ({count} ship): the transcript should contain {needle:?} -- \
                 update the count in the same change as the pack"
            );
        }
    }
}

/// The kubectl pack's shipped rule ids, and the retired exclusion claim.
///
/// ADR-001 (2026-09-19) absorbed org-rule-guard.py's rule 4 as
/// `packs/kubectl.json`, and the same change removed the pre-ADR statements
/// -- the README's "It does not cover `kubectl` mutations", quick-start's
/// "there is deliberately no kubectl pack and there will not be one", the
/// coexistence suite's "PERMANENTLY not absorbed". This keeps each of them
/// from returning on a surface an operator reads first. docs/adr/001 quotes
/// the old wording as superseded history, and plan.md and the
/// infrastructure note carry quote-and-retract residuals; both sit outside
/// this scan set on purpose.
///
/// The 2026-09-25 sweep found two post-ADR survivors of the same fiction:
/// the infrastructure note's "How to apply" paragraph still called the
/// kubectl rule permanently excluded from absorption (contradicting its own
/// rule-4 bullet), and the wrapper-fallback doc plus the deploy script
/// still justified the wrapper skip with "absent from every shipped pack"
/// -- false since the pack ships and lists the keyword; the skip is
/// wrapper-channel policy, not pack absence. Both phrasings are banned
/// below, and the two non-scanned homes of the second one are asserted
/// directly.
#[test]
fn kubectl_pack_is_documented_as_shipped_and_the_exclusion_claim_stays_dead() {
    let pack: serde_json::Value = serde_json::from_str(&repo_relative("packs/kubectl.json"))
        .expect("kubectl pack should be valid JSON");
    let rule_ids: Vec<&str> = pack["guarded_patterns"]
        .as_array()
        .expect("kubectl pack should carry guarded_patterns")
        .iter()
        .map(|rule| rule["id"].as_str().expect("rule should carry an id"))
        .collect();
    assert_eq!(
        rule_ids,
        [
            "kubectl-delete",
            "kubectl-mutating-verb",
            "kubectl-create-outside-argo"
        ],
        "the kubectl pack's rule ids changed; update quick-start's coverage \
         table, the README row and this guard together"
    );

    let quick = quick_start();
    for id in &rule_ids {
        assert!(
            quick.contains(id),
            "quick-start.md's coverage table should name kubectl rule `{id}`"
        );
    }
    assert!(
        quick.contains(&format!("| `kubectl` | {} |", rule_ids.len())),
        "quick-start.md's coverage table should carry a kubectl row with \
         {} rules",
        rule_ids.len()
    );

    let readme = repo_relative("README.md");
    assert!(
        readme.contains("Its `kubectl` rules are blanket, not ArgoCD-aware"),
        "README's non-goals should describe the kubectl pack as it ships -- \
         blanket, not ArgoCD-aware (ADR-001)"
    );

    // The coexistence documentation records the absorption, not the
    // exclusion: the migration guide's rule table says double-deny, and the
    // infrastructure note says rule 4 moved to the pack.
    let migration = repo_relative("docs/operators/migration-from-org-rule-guard.md");
    assert!(
        migration.contains("**Covered by both**"),
        "the org-rule-guard migration guide should keep recording mutating \
         kubectl as denied by both guards during coexistence"
    );
    let infrastructure = repo_relative("docs/notes/existing-enforcement-infrastructure.md");
    assert!(
        infrastructure.contains("absorbed 2026-09-19 as the `kubectl`"),
        "existing-enforcement-infrastructure.md should keep recording rule 4 \
         as absorbed by the kubectl pack"
    );

    // The wrapper channel's skip is policy ("never shadowed per policy",
    // src/documented_commands.rs), not pack absence: the shipped kubectl
    // pack lists the keyword and guards the hook front-end only. Neither
    // the operator doc nor the deploy script may explain the skip with the
    // pre-ADR "absent from every shipped pack" rationale.
    for (path, text) in [
        (
            "docs/operators/path-wrapper-fallback.md",
            repo_relative("docs/operators/path-wrapper-fallback.md"),
        ),
        (
            "scripts/deploy-path-wrappers.sh",
            repo_relative("scripts/deploy-path-wrappers.sh"),
        ),
    ] {
        assert!(
            !text.contains("absent from every shipped pack"),
            "{path} justifies the kubectl wrapper skip with pack absence -- \
             the kubectl pack ships and lists the keyword; the skip is \
             wrapper-channel policy (ADR-001)"
        );
    }
    assert!(
        repo_relative("docs/operators/path-wrapper-fallback.md").contains("never shadowed"),
        "path-wrapper-fallback.md should keep describing kubectl as never \
         shadowed by the wrapper"
    );

    let mut scanned: Vec<(String, String)> = OPERATOR_FACING_DOCS
        .iter()
        .map(|doc| (doc.to_string(), repo_relative(doc)))
        .collect();
    scanned.push(("README.md".to_owned(), readme));
    scanned.push(("AGENTS.md".to_owned(), repo_relative("AGENTS.md")));

    // (needle, why it is wrong) -- the same shape
    // `operator_docs_do_not_cite_a_fictional_surface` uses.
    let banned = [
        (
            "no kubectl pack",
            "ADR-001 shipped the kubectl pack; a doc may describe its scope \
             but not claim it does not exist",
        ),
        (
            "deliberately no kubectl",
            "the pre-ADR-001 exclusion wording quick-start carried until \
             2026-09-19",
        ),
        (
            "It does not cover `kubectl`",
            "the pre-ADR-001 README non-goal; the kubectl pack covers these, \
             blanket rather than ArgoCD-aware",
        ),
        (
            "PERMANENTLY not absorbed",
            "the pre-ADR-001 coexistence-suite wording; rule 4 is absorbed",
        ),
        (
            "permanently excluded from absorption",
            "the pre-ADR-001 how-to-apply wording the infrastructure note \
             carried until 2026-09-25; rule 4 is absorbed",
        ),
        (
            "absent from every shipped pack",
            "the pre-ADR-001 wrapper-skip rationale; the kubectl pack ships \
             and lists the keyword, so the skip is wrapper-channel policy",
        ),
    ];
    for (doc, text) in &scanned {
        for (needle, why) in banned {
            assert!(!text.contains(needle), "{doc} cites {needle:?} -- {why}");
        }
    }
}

/// Operator-facing docs must not resurrect the fictional inventory the
/// 2026-08-25 audit removed from quick-start.md.
///
/// The audit fixed one file. `training-manual.md`, `examples/README.md` and
/// `onboarding-guide.md` kept citing a `vault` pack (the shipped pack is
/// `openbao`), a `vault-kv-destroy` pattern id `icg explain` rejects, and a
/// `~/.config/claude-code/settings.json` hook shape no harness reads --
/// which is what a newcomer following the onboarding path actually typed.
#[test]
fn operator_docs_do_not_cite_a_fictional_surface() {
    let docs = OPERATOR_FACING_DOCS;

    // (needle, why it is wrong)
    let banned = [
        ("packs/vault.json", "the shipped OpenBao pack is `openbao`"),
        (
            "vault-kv-destroy",
            "the shipped pattern id is `openbao-destructive-verb`",
        ),
        (
            "~/.config/claude-code",
            "no harness reads this path; hooks live in ~/.claude/settings.json",
        ),
        (
            "~/.config/codex-cli",
            "the Codex CLI reads ~/.codex/hooks.json",
        ),
        (
            "releases/download/v0.1.0",
            "v0.1.0 is an orphaned tag that never carried artifacts",
        ),
        (
            "irreversible-command-gate/v0.1.0/packs/",
            "there is no v0.1.0 tag to fetch packs from",
        ),
        (
            "\"verdict\": \"deny\"",
            "the hook emits a PreToolUse envelope, not an icg-specific verdict object",
        ),
        (
            "ICG_PACK_PATH",
            "the environment variables are ICG_PACK_DIR and ICG_RULE_PACK",
        ),
    ];

    for doc in docs {
        let text = repo_relative(doc);
        for (needle, why) in banned {
            assert!(!text.contains(needle), "{doc} cites {needle:?} -- {why}");
        }
    }
}

/// Any pattern id an operator doc tells the reader to pass to `icg explain`
/// must actually exist in a shipped pack.
#[test]
fn documented_pattern_ids_exist_in_a_shipped_pack() {
    let packs_dir = audited_checkout().join("packs");
    let mut shipped: Vec<String> = Vec::new();
    for entry in fs::read_dir(&packs_dir).expect("packs/ should be readable") {
        let path = entry.expect("directory entry").path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let pack: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).expect("pack parses");
        for pattern in pack["guarded_patterns"].as_array().unwrap() {
            shipped.push(pattern["id"].as_str().unwrap().to_owned());
        }
    }

    for doc in OPERATOR_FACING_DOCS {
        let text = repo_relative(doc);
        for line in text.lines() {
            let Some(rest) = line.split("icg explain --pattern ").nth(1) else {
                continue;
            };
            let raw = rest.split_whitespace().next().unwrap_or_default();
            // `<id>`, `<pattern-id>`, `$PATTERN` and friends are placeholders.
            if raw.starts_with('<') || raw.starts_with('$') || raw.starts_with('{') {
                continue;
            }
            let cited = raw.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-');
            if cited.is_empty() {
                continue;
            }
            assert!(
                shipped.iter().any(|id| id == cited),
                "{doc} tells the reader to run `icg explain --pattern {cited}`, \
                 but no shipped pack defines that pattern"
            );
        }
    }
}

/// Install instructions must name the release this tree would cut.
///
/// Docs said "no GitHub release has been cut yet" for weeks after the tag
/// existed, and before that pointed at a `v0.1.0` that was orphaned. Pin the
/// version they cite to Cargo.toml so the two move together.
#[test]
fn install_docs_cite_the_current_release_version() {
    let cargo = repo_relative("Cargo.toml");
    let version = cargo
        .lines()
        .find_map(|line| line.strip_prefix("version = \""))
        .and_then(|rest| rest.split('"').next())
        .expect("Cargo.toml should declare a version");
    let tag = format!("v{version}");

    for doc in [
        "README.md",
        "docs/quick-start.md",
        "docs/onboarding-guide.md",
        "docs/examples/README.md",
        "docs/operators/training-manual.md",
    ] {
        let text = repo_relative(doc);
        assert!(
            text.contains("releases/download/"),
            "{doc} should tell the reader where to get the release binary"
        );
        assert!(
            text.contains(&format!("releases/download/{tag}")),
            "{doc} cites a release other than the current {tag}"
        );
        for stale in [
            "No GitHub release has been cut",
            "no release has been cut",
            "No end-to-end release has been cut",
        ] {
            assert!(
                !text.contains(stale),
                "{doc} still claims no release exists, but {tag} is tagged"
            );
        }
    }
}

/// Rule packs are release data installed to /etc/icg on arbitrary hosts.
/// Their text may not point at a file in one operator's home directory.
#[test]
fn packs_do_not_reference_paths_outside_this_repository() {
    let packs_dir = audited_checkout().join("packs");
    for entry in fs::read_dir(&packs_dir).expect("packs/ readable") {
        let path = entry.expect("entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let text = fs::read_to_string(&path).unwrap();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();

        for offender in ["~/CLAUDE.md", "~/scratch/", "/home/coding"] {
            assert!(
                !text.contains(offender),
                "{name} points at {offender}, which does not exist for anyone \
                 who installs this pack from a release"
            );
        }

        // `~/.config/<app>/creds` is a generic destination the redirect tells
        // the caller to create, not a reference to an existing document --
        // so tildes are allowed only in that placeholder shape.
        for capture in text.split("~/").skip(1) {
            let referenced: String = capture
                .chars()
                .take_while(|c| !c.is_whitespace() && *c != '`' && *c != '"')
                .collect();
            assert!(
                referenced.starts_with(".config/"),
                "{name} references the home-directory path ~/{referenced}; \
                 pack text may only name a generic ~/.config destination"
            );
        }
    }
}

/// Every `icg <subcommand>` a doc shows in a runnable position must exist.
///
/// The audits so far checked pack ids, pattern ids, hook shapes and release
/// URLs. They did not check the CLI itself, so six invented commands survived
/// in the deeper sections a reader reaches after the install pages --
/// `icg alert create`, `icg audit`, `icg benchmark`, `icg export`,
/// `icg validate-pack`, `icg verify-coverage`, `icg config`. Each is
/// presented as something to type.
#[test]
fn documented_subcommands_all_exist() {
    let output = Command::new(env!("CARGO_BIN_EXE_icg"))
        .arg("--help")
        .output()
        .expect("icg --help should run");
    let help = String::from_utf8_lossy(&output.stdout).into_owned();

    let mut real: BTreeSet<String> = BTreeSet::new();
    let mut in_commands = false;
    for line in help.lines() {
        if line.starts_with("Commands:") {
            in_commands = true;
            continue;
        }
        if line.starts_with("Options:") {
            break;
        }
        if !in_commands {
            continue;
        }
        if let Some(word) = line.split_whitespace().next() {
            if word.chars().all(|c| c.is_ascii_lowercase() || c == '-') && !word.is_empty() {
                real.insert(word.to_owned());
            }
        }
    }
    assert!(
        real.contains("check") && real.contains("hook"),
        "failed to parse the subcommand list out of `icg --help`"
    );
    // `wrapper` is real but `#[command(hide = true)]`, so it never appears in
    // --help. Docs are right to name it.
    real.insert("wrapper".to_owned());

    let root = &audited_checkout();
    let mut offenders: Vec<String> = Vec::new();

    for doc in markdown_files(&root.join("docs"))
        .into_iter()
        .chain([root.join("README.md"), root.join("AGENTS.md")])
    {
        let Ok(text) = fs::read_to_string(&doc) else {
            continue;
        };
        let relative = doc.strip_prefix(root).unwrap_or(&doc).display().to_string();

        // The ideas ledger names commands that were *proposed* and in most
        // cases killed; archived audits describe a tree that no longer
        // exists. Neither tells a reader to run anything.
        if relative.contains("ideas-ledger") || relative.contains("notes/archive/") {
            continue;
        }

        let mut fenced = false;
        for (number, line) in text.lines().enumerate() {
            if line.trim_start().starts_with("```") {
                fenced = !fenced;
                continue;
            }
            // Only a fenced line, or an inline `icg …` span, is a runnable
            // position. Prose like "icg intercepts the call" is not.
            // A line that names a command in order to say it does not exist
            // is a correction, not an instruction. "There is no `icg alert`"
            // must be allowed to say so.
            if disclaims_a_command(line) {
                continue;
            }
            let candidates = if fenced {
                subcommands_after_icg(line)
            } else {
                inline_code_subcommands_after_icg(line)
            };
            for candidate in candidates {
                if !real.contains(&candidate) {
                    offenders.push(format!("{relative}:{}: icg {candidate}", number + 1));
                }
            }
        }
    }

    assert!(
        offenders.is_empty(),
        "docs show {} `icg <subcommand>` invocation(s) that do not exist:\n  {}",
        offenders.len(),
        offenders.join("\n  ")
    );
}

fn markdown_files(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return found;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(markdown_files(&path));
        } else if path.extension().and_then(|e| e.to_str()) == Some("md") {
            found.push(path);
        }
    }
    found
}

/// Subcommand words following an `icg` in *command position*.
///
/// Command position means the line's first token, or the first token after a
/// shell separator. Prose mentioning icg mid-sentence -- including a `#`
/// comment inside a fence, or markdown heredoc'd into a file -- is not a
/// runnable invocation and must not be flagged.
fn subcommands_after_icg(line: &str) -> Vec<String> {
    let trimmed = line.trim_start();
    if trimmed.starts_with('#') || trimmed.starts_with("//") {
        return Vec::new();
    }

    let mut found = Vec::new();
    let bytes = line.as_bytes();
    let mut search = 0usize;
    while let Some(offset) = line[search..].find("icg ") {
        let at = search + offset;
        // Everything before `icg` on this line, with any path prefix removed.
        let before = line[..at].trim_end_matches(|c: char| c != ' ' && c != '\t');
        let prefix = before.trim();
        let in_command_position = prefix.is_empty()
            || prefix.ends_with('$')
            || prefix.ends_with('|')
            || prefix.ends_with("&&")
            || prefix.ends_with("||")
            || prefix.ends_with(';')
            || prefix.ends_with("sudo")
            || prefix.ends_with("run");
        // `icg` must also start a word.
        let starts_word =
            at == 0 || matches!(bytes[at - 1], b' ' | b'$' | b'|' | b'(' | b'/' | b'\t');
        search = at + 4;
        if !starts_word || !in_command_position {
            continue;
        }
        // Skip a path prefix like ./target/release/icg -- still a real call.
        if let Some(word) = line[search..].split_whitespace().next() {
            if word.starts_with('-') || word.starts_with('<') || word.starts_with('$') {
                continue;
            }
            let cleaned: String = word
                .chars()
                .take_while(|c| c.is_ascii_lowercase() || *c == '-')
                .collect();
            if !cleaned.is_empty() {
                found.push(cleaned);
            }
        }
    }
    found
}

/// The same, but only inside inline code spans, so prose cannot trip it.
fn inline_code_subcommands_after_icg(line: &str) -> Vec<String> {
    let mut found = Vec::new();
    for span in line.split('`').skip(1).step_by(2) {
        found.extend(subcommands_after_icg(span));
    }
    found
}

/// Does this line name a command in order to deny that it exists?
fn disclaims_a_command(line: &str) -> bool {
    let lowered = line.to_ascii_lowercase();
    [
        "there is no",
        "does not exist",
        "never existed",
        "no such command",
        "is not a subcommand",
        "not a real subcommand",
    ]
    .iter()
    .any(|phrase| lowered.contains(phrase))
}

/// Every long flag a doc passes to an `icg` subcommand must exist on it.
///
/// `documented_subcommands_all_exist` catches an invented *command*; it does
/// not catch an invented *flag* on a real one, which is how
/// `icg status --severity`, `--by-severity`, `--summary`, `--rate`,
/// `--compare-weeks`, `--report`, `--tag`, `--by-session`,
/// `icg new-pack --id/--mode`, `icg update --dry-run/--rollback` and
/// `icg export-denial --id/--output` all survived. Each reads as a working
/// invocation and exits 2.
#[test]
fn documented_flags_exist_on_their_subcommand() {
    let root = &audited_checkout();
    let mut offenders: Vec<String> = Vec::new();

    for doc in markdown_files(&root.join("docs"))
        .into_iter()
        .chain([root.join("README.md"), root.join("AGENTS.md")])
    {
        let Ok(text) = fs::read_to_string(&doc) else {
            continue;
        };
        let relative = doc.strip_prefix(root).unwrap_or(&doc).display().to_string();
        if relative.contains("ideas-ledger") || relative.contains("notes/archive/") {
            continue;
        }

        let mut fenced = false;
        for (number, line) in text.lines().enumerate() {
            if line.trim_start().starts_with("```") {
                fenced = !fenced;
                continue;
            }
            if !fenced || disclaims_a_command(line) {
                continue;
            }
            let trimmed = line.trim_start();
            if trimmed.starts_with('#') || trimmed.starts_with("//") {
                continue;
            }
            let Some(rest) = invocation_after_icg(line) else {
                continue;
            };
            let Some((path, flags)) = split_invocation(&rest) else {
                continue;
            };
            let Some(accepted) = flags_for_subcommand(&path) else {
                continue; // not a real subcommand: the other test owns that
            };
            for flag in flags {
                if !accepted.contains(&flag) {
                    offenders.push(format!(
                        "{relative}:{}: icg {} {flag}",
                        number + 1,
                        path.join(" ")
                    ));
                }
            }
        }
    }

    assert!(
        offenders.is_empty(),
        "docs pass {} flag(s) that the subcommand does not accept:\n  {}",
        offenders.len(),
        offenders.join("\n  ")
    );
}

/// The text following an `icg` in command position, if any.
fn invocation_after_icg(line: &str) -> Option<String> {
    // Stop at a shell pipe or redirect: what follows belongs to another program.
    let head = line
        .split(" | ")
        .next()
        .unwrap_or(line)
        .split('>')
        .next()
        .unwrap_or(line);
    let bytes = head.as_bytes();
    let mut search = 0usize;
    while let Some(offset) = head[search..].find("icg ") {
        let at = search + offset;
        let before = head[..at].trim_end_matches(|c: char| c != ' ' && c != '\t');
        let prefix = before.trim();
        let command_position = prefix.is_empty()
            || prefix.ends_with('$')
            || prefix.ends_with('|')
            || prefix.ends_with("&&")
            || prefix.ends_with(';')
            || prefix.ends_with("sudo");
        let starts_word =
            at == 0 || matches!(bytes[at - 1], b' ' | b'$' | b'|' | b'(' | b'/' | b'\t');
        search = at + 4;
        if command_position && starts_word {
            return Some(head[search..].to_string());
        }
    }
    None
}

/// Split `check --command "git push --force"` into (["check"], ["--command"]).
///
/// Flags inside a quoted argument belong to the guarded command, not to icg --
/// `icg check --command "git push --force origin main"` is the single most
/// common line in these docs and must not be read as `icg check --force`.
fn split_invocation(rest: &str) -> Option<(Vec<String>, Vec<String>)> {
    let mut path = Vec::new();
    let mut flags = Vec::new();
    let mut quote: Option<char> = None;
    let mut current = String::new();
    let mut words: Vec<String> = Vec::new();

    for character in rest.chars() {
        match quote {
            Some(q) if character == q => quote = None,
            Some(_) => {}
            None if character == '"' || character == '\'' => quote = Some(character),
            None if character.is_whitespace() => {
                if !current.is_empty() {
                    words.push(std::mem::take(&mut current));
                }
                continue;
            }
            None => {}
        }
        if quote.is_none() && (character == '"' || character == '\'') {
            continue;
        }
        if quote.is_some() && (character == '"' || character == '\'') {
            continue;
        }
        current.push(character);
    }
    if !current.is_empty() && quote.is_none() {
        words.push(current);
    }

    let mut seen_flag = false;
    for word in words {
        if word.starts_with("--") {
            seen_flag = true;
            let name = word.split('=').next().unwrap_or(&word);
            // `--command|--stdin|--file` is alternation notation, not a call.
            if name.contains('|') || name.ends_with(')') {
                return None;
            }
            flags.push(name.to_string());
        } else if !seen_flag
            && word.chars().all(|c| c.is_ascii_lowercase() || c == '-')
            && !word.is_empty()
        {
            path.push(word);
        }
    }
    (!path.is_empty()).then_some((path, flags))
}

/// Long flags `icg <path…> --help` accepts, or None if the path is not real.
fn flags_for_subcommand(path: &[String]) -> Option<BTreeSet<String>> {
    // Try the deepest path first, then fall back to the top-level subcommand:
    // `backup create` has its own flags, but `status` has no nested commands.
    for depth in (1..=path.len().min(2)).rev() {
        let mut args: Vec<&str> = path[..depth].iter().map(String::as_str).collect();
        args.push("--help");
        let output = Command::new(env!("CARGO_BIN_EXE_icg")).args(&args).output();
        let Ok(output) = output else { continue };
        if !output.status.success() {
            continue;
        }
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        let mut flags = BTreeSet::new();
        for line in text.lines() {
            for token in line.split_whitespace() {
                if let Some(flag) = token.strip_suffix(',') {
                    if flag.starts_with("--") {
                        flags.insert(flag.to_string());
                    }
                }
                if token.starts_with("--") {
                    let name = token
                        .split(['=', '<', '[', ','])
                        .next()
                        .unwrap_or(token)
                        .to_string();
                    if name.len() > 2 {
                        flags.insert(name);
                    }
                }
            }
        }
        return Some(flags);
    }
    None
}

/// No operator doc may describe the PATH wrapper as unimplemented.
///
/// `troubleshooting_does_not_claim_the_wrapper_is_unimplemented` guards one
/// file by one phrase. `deployment-guide.md` said the same thing in two other
/// wordings -- "not a production wrapper yet", "a parser scaffold [that] does
/// not execute a real binary" -- and told the reader not to create the
/// symlinks at all. argv[0] dispatch ships: the wrapper denies with a
/// non-zero exit and otherwise execs the real binary (wrapper_deny_tests.rs).
#[test]
fn no_doc_claims_the_wrapper_is_unimplemented() {
    let stale = [
        "subcommand is not implemented",
        "not a production wrapper",
        "parser scaffold",
        "does not execute a real binary",
        "Do not create PATH-shadowing symlinks",
        "wrapper is not yet implemented",
    ];

    let root = &audited_checkout();
    let mut offenders = Vec::new();
    for doc in markdown_files(&root.join("docs"))
        .into_iter()
        .chain([root.join("README.md"), root.join("AGENTS.md")])
    {
        let Ok(text) = fs::read_to_string(&doc) else {
            continue;
        };
        let relative = doc.strip_prefix(root).unwrap_or(&doc).display().to_string();
        if relative.contains("ideas-ledger") || relative.contains("notes/archive/") {
            continue;
        }
        for phrase in stale {
            if text.contains(phrase) {
                offenders.push(format!("{relative}: {phrase:?}"));
            }
        }
    }

    assert!(
        offenders.is_empty(),
        "docs still describe the shipped PATH wrapper as unimplemented:\n  {}",
        offenders.join("\n  ")
    );
}

/// The guard performs no identity check, and the docs must say so.
///
/// Four rules tell the caller that "a human" should run the operation
/// instead. Nothing in the engine distinguishes a human from an agent --
/// there is no isatty, getuid or SUDO_USER anywhere in `src/` -- so that
/// phrasing describes a procedure, and a reader who assumes otherwise has
/// assumed a control that does not exist.
#[test]
fn docs_state_that_the_guard_does_not_check_caller_identity() {
    let readme = repo_relative("README.md");
    assert!(
        readme.contains("It does not know who is calling."),
        "the README's non-goals must state that no identity check exists"
    );

    let quick_start = quick_start();
    assert!(
        quick_start.contains("**audited** escape hatch, not a restricted one"),
        "quick-start must describe ICG_DISABLED as audited rather than restricted"
    );
    assert!(
        !quick_start.contains("operator-controlled escape hatch"),
        "quick-start must not imply ICG_DISABLED is restricted to an operator; \
         it is an environment variable the guarded agent can set"
    );

    let deployment = repo_relative("docs/operators/deployment-guide.md");
    assert!(
        deployment.contains("### Scoping the wrapper to the agent"),
        "the deployment guide must explain how to scope the wrapper's symlinks \
         so they reach the agent without shadowing the operator's shell"
    );
}

/// Build instructions must not hard-code where cargo puts its output.
///
/// The hosts this repository is built on pin one cargo target directory
/// per repo: the cargo wrapper points every build of this repo at
/// `/build/irreversible-command-gate`, overriding the global
/// `~/.cargo/config.toml`'s legacy shared default and any per-invocation
/// `CARGO_TARGET_DIR` (a `--target-dir` outside that directory is
/// refused outright). A doc that runs a freshly built binary from an
/// assumed in-checkout `target/release` path is therefore wrong on those
/// hosts (the path does
/// not exist -- `install.sh` grew its `cargo metadata` fallback after a
/// "cannot stat" failure on exactly this), and a reader who "fixes" it by
/// redirecting the build into the checkout or under `/home` recreates the
/// 2026-09-07 incident that policy exists to prevent: a relative target dir
/// resolved against `~/.cargo` filled `/home` to 99%. The sanctioned forms
/// are the ones the repo itself uses -- `cargo run --release`, and
/// `install.sh --from-checkout` / `cargo metadata`'s `target_directory`
/// for locating the artifact.
#[test]
fn docs_do_not_hardcode_the_cargo_build_output_location() {
    let root = audited_checkout();
    let docs = OPERATOR_FACING_DOCS
        .iter()
        .map(|relative| root.join(relative))
        .chain([
            root.join("README.md"),
            root.join("AGENTS.md"),
            // Shell/tape assets are all instruction -- no fences to stay
            // inside.
            root.join("docs/assets/demo.sh"),
            root.join("docs/assets/demo.tape"),
        ]);

    let mut offenders = Vec::new();
    for doc in docs {
        let text = fs::read_to_string(&doc)
            .unwrap_or_else(|error| panic!("should read {}: {error}", doc.display()));
        let relative = doc
            .strip_prefix(&root)
            .unwrap_or(&doc)
            .display()
            .to_string();
        // In markdown only fenced blocks are instructions; prose may
        // discuss the policy (and this file's own doc comments do).
        let is_markdown = relative.ends_with(".md");
        let mut fenced = false;
        for (number, line) in text.lines().enumerate() {
            if is_markdown && line.trim_start().starts_with("```") {
                fenced = !fenced;
                continue;
            }
            if is_markdown && !fenced {
                continue;
            }
            if line.contains("target/release") {
                offenders.push(format!(
                    "{relative}:{}: hard-coded build-output path -- resolve it \
                     via cargo metadata / install.sh --from-checkout, or use \
                     cargo run --release",
                    number + 1
                ));
            }
            if directs_build_output_into_home(line) {
                offenders.push(format!(
                    "{relative}:{}: directs cargo build output into /home",
                    number + 1
                ));
            }
        }
    }

    assert!(
        offenders.is_empty(),
        "docs carry build instructions that assume or recreate an in-/home \
         target directory:\n  {}",
        offenders.join("\n  ")
    );
}

/// A line that points cargo's build output under `/home` -- the filesystem
/// the shared-target policy keeps build output off.
fn directs_build_output_into_home(line: &str) -> bool {
    const HOME_ROOTS: [&str; 3] = ["/home", "$HOME", "~/"];
    let home_rooted = |value: &str| {
        let value = value.trim_matches(|c| c == '"' || c == '\'');
        HOME_ROOTS.iter().any(|root| value.starts_with(root))
    };
    let words: Vec<&str> = line.split_whitespace().collect();
    words.iter().any(|word| {
        word.strip_prefix("CARGO_TARGET_DIR=")
            .or_else(|| word.strip_prefix("--target-dir="))
            .is_some_and(home_rooted)
    }) || words
        .windows(2)
        .any(|pair| pair[0] == "--target-dir" && home_rooted(pair[1]))
}

/// Every stanza in the coverage-justification record must name a real rule.
///
/// `coverage-diff` cannot distinguish a widening from a narrowing, so it
/// flags any regex change on a destructive pattern and CI requires a
/// `## <pattern-id>` stanza in packs/coverage-justifications.md. That file is
/// a standing waiver list, so it needs its own guard: a stanza naming a rule
/// that no longer exists is dead weight that quietly grows, and a typo in an
/// id is a waiver that silently covers nothing.
#[test]
fn coverage_justifications_name_real_patterns() {
    let record = repo_relative("packs/coverage-justifications.md");
    let packs_dir = audited_checkout().join("packs");

    let mut shipped: BTreeSet<String> = BTreeSet::new();
    for entry in fs::read_dir(&packs_dir).expect("packs/ readable") {
        let path = entry.expect("entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let pack: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).expect("pack parses");
        for field in ["guarded_patterns", "safe_patterns"] {
            for pattern in pack[field].as_array().unwrap() {
                shipped.insert(pattern["id"].as_str().unwrap().to_owned());
            }
        }
        for field in ["tool_keywords", "applies_to", "guarded_order"] {
            shipped.insert(format!("{}:{field}", pack["id"].as_str().unwrap()));
        }
    }

    for line in record.lines() {
        let Some(id) = line.strip_prefix("## ") else {
            continue;
        };
        let id = id.trim();
        assert!(
            shipped.contains(id),
            "packs/coverage-justifications.md has a stanza for `{id}`, which no \
             shipped pack defines. Either the id is a typo -- in which case the \
             waiver covers nothing and CI will still stop -- or the rule is gone \
             and the stanza should be removed."
        );
    }
}

/// The engine's no-network guarantee and its one exception
/// (bead `irrevers-d8469484`).
///
/// `tests/no_network_boundary_tests.rs` enforces the guarantee against the
/// engine; this guard holds the prose to it. README.md, AGENTS.md rule 3,
/// deployment-guide.md, training-manual.md and onboarding-guide.md each
/// stated the guarantee absolutely -- "does no network I/O", "evaluates
/// commands without network access", "doesn't make network calls" --
/// while the shipped `git-stale-remote-head-push` rule runs a live
/// `git ls-remote` before every non-force `git push`
/// (`push_requires_current_remote_head` -> `check_remote_head_stale` in
/// src/engine.rs), the exception documented in
/// docs/notes/no-network-boundary.md. The reconciled pages state the
/// exception wherever they state the claim, so a reader sizing what an
/// `icg check` may touch no longer rules out a network round trip the
/// shipped packs actually make. The needles below are the absolute
/// phrasings; a page may carry one only with the exception named in the
/// same document.
#[test]
fn no_network_claims_name_the_stale_remote_head_exception() {
    let claim_needles = [
        ("no network i/o", "README's absolute sentence"),
        (
            "without network access",
            "deployment-guide's absolute sentence",
        ),
        ("make network calls", "onboarding-guide's FAQ answer"),
        ("zero network", "training-manual's design-principle list"),
        (
            "doesn't require external calls",
            "training-manual's design-principle list",
        ),
    ];
    let names_the_exception = |text: &str| {
        let lowered = text.to_ascii_lowercase();
        lowered.contains("stale-remote-head") || lowered.contains("ls-remote")
    };

    let mut scanned: Vec<(String, String)> = OPERATOR_FACING_DOCS
        .iter()
        .map(|doc| (doc.to_string(), repo_relative(doc)))
        .collect();
    scanned.push(("README.md".to_owned(), repo_relative("README.md")));
    scanned.push(("AGENTS.md".to_owned(), repo_relative("AGENTS.md")));

    for (doc, text) in &scanned {
        let lowered = text.to_ascii_lowercase();
        for (needle, origin) in claim_needles {
            if lowered.contains(needle) && !names_the_exception(text) {
                panic!(
                    "{doc} states the no-network guarantee ({origin}) without \
                     naming its one exception -- the stale-remote-head lookup \
                     before a non-force `git push`, documented in \
                     docs/notes/no-network-boundary.md"
                );
            }
        }
    }

    // The reconciled surfaces must keep stating the exception explicitly,
    // not merely avoid the needles above: activation (the rule and its
    // ls-remote lookup), failure behavior, and fail-open semantics.
    let readme = repo_relative("README.md");
    for marker in [
        "git-stale-remote-head-push",
        "ls-remote",
        "fails open",
        "docs/notes/no-network-boundary.md",
    ] {
        assert!(
            readme.contains(marker),
            "README.md's no-network sentence must keep naming {marker}"
        );
    }
    let deployment = repo_relative("docs/operators/deployment-guide.md");
    for marker in [
        "git-stale-remote-head-push",
        "ls-remote",
        "fails open",
        "../notes/no-network-boundary.md",
    ] {
        assert!(
            deployment.contains(marker),
            "deployment-guide.md's network paragraph must keep naming {marker}"
        );
    }
    for (doc, text) in [
        (
            "docs/operators/training-manual.md",
            repo_relative("docs/operators/training-manual.md"),
        ),
        (
            "docs/onboarding-guide.md",
            repo_relative("docs/onboarding-guide.md"),
        ),
        (
            "docs/developers/README.md",
            repo_relative("docs/developers/README.md"),
        ),
    ] {
        assert!(
            names_the_exception(&text),
            "{doc} must keep naming the stale-remote-head exception to the \
             no-network guarantee"
        );
    }

    // The exception the docs describe is the one that ships: the pack
    // defines the rule with the push-gated predicate and a deny redirect.
    let pack: serde_json::Value =
        serde_json::from_str(&repo_relative("packs/git.json")).expect("git pack parses");
    let rule = pack["guarded_patterns"]
        .as_array()
        .expect("git pack should carry guarded_patterns")
        .iter()
        .find(|pattern| pattern["id"] == "git-stale-remote-head-push")
        .expect(
            "packs/git.json should define git-stale-remote-head-push; \
                 the docs' exception names it",
        );
    assert_eq!(
        rule["predicate_name"], "push_requires_current_remote_head",
        "the documented exception must stay the push-gated predicate"
    );
    assert_eq!(
        rule["redirect"]["channel"], "deny",
        "the stale-remote-head rule must keep denying a stale push"
    );

    // ...and the canonical note must keep describing it.
    let note = repo_relative("docs/notes/no-network-boundary.md");
    for marker in [
        "git-stale-remote-head-push",
        "push_requires_current_remote_head",
        "ls-remote",
        "fails open",
    ] {
        assert!(
            note.contains(marker),
            "docs/notes/no-network-boundary.md must keep naming {marker}"
        );
    }
}

/// The architecture figure must not contradict the no-network boundary note
/// (bead `irrevers-a02dc12f`).
///
/// `docs/assets/icg-flow.svg` carried the guarantee absolutely --
/// "deterministic · no network I/O", at the exact spot a reader sizes what
/// an evaluation may touch -- while the shipped `git-stale-remote-head-push`
/// rule runs a live `git ls-remote` before every non-force `git push`, the
/// exception `no_network_claims_name_the_stale_remote_head_exception` above
/// already holds the prose to. A figure is prose's most-quoted surface and
/// no markdown needle reaches inside an SVG, so this guard applies the same
/// rule to every figure the docs ship -- state the claim, name the exception
/// -- and then pins the figure's acknowledgment to the exception's three
/// documented parts: the single live lookup, its non-force-push gate, and
/// its fail-open error handling. The figure's `<desc>` and README's `alt`
/// for the same `<img>` are the alt text a non-visual reader gets, so both
/// must carry the exception too, not just the rendered shapes.
#[test]
fn flow_diagram_states_the_network_exception_with_its_claim() {
    let claim_needles = ["no network i/o", "no network io"];
    let names_the_exception = |text: &str| {
        let lowered = text.to_ascii_lowercase();
        lowered.contains("stale-remote-head") || lowered.contains("ls-remote")
    };

    // Sweep every SVG the docs ship, so a second diagram stating the claim
    // absolutely fails here rather than shipping.
    let assets = audited_checkout().join("docs/assets");
    let mut swept = 0usize;
    let mut entries: Vec<PathBuf> = fs::read_dir(&assets)
        .unwrap_or_else(|error| panic!("should list {}: {error}", assets.display()))
        .map(|entry| entry.expect("asset entry should stat").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.extension().and_then(|ext| ext.to_str()) != Some("svg") {
            continue;
        }
        swept += 1;
        let text = fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("should read {}: {error}", path.display()));
        let lowered = flattened(&text).to_ascii_lowercase();
        for needle in claim_needles {
            assert!(
                !lowered.contains(needle) || names_the_exception(&text),
                "{} states the no-network guarantee ({needle}) without naming \
                 its one exception -- the stale-remote-head lookup before a \
                 non-force `git push`, documented in \
                 docs/notes/no-network-boundary.md",
                path.display()
            );
        }
    }
    assert!(
        swept > 0,
        "the figure sweep should have found SVGs under docs/assets; the \
         extension filter has probably rotted"
    );

    // The flow figure's acknowledgment must keep naming all three documented
    // parts of the exception, not merely dodge the claim needles.
    let flow = repo_relative("docs/assets/icg-flow.svg");
    let flat = flattened(&flow);
    for marker in ["ls-remote", "single", "non-force", "fails open"] {
        assert!(
            flat.contains(marker),
            "icg-flow.svg's no-network footnote must keep naming {marker}: \
             the single live lookup, its non-force-push gate, and its \
             fail-open error handling are the exception as documented"
        );
    }

    // The figure's own alt text -- its <desc> -- carries the exception too.
    assert!(
        names_the_exception(&svg_desc(&flow)),
        "icg-flow.svg's <desc> is the alt text a screen reader gets; it must \
         name the stale-remote-head exception like the rendered figure does"
    );

    // ...and so must README's alt attribute for the same <img>, which
    // duplicates the desc outside the SVG file.
    let readme = repo_relative("README.md");
    let Some((_, after_src)) = readme.split_once("icg-flow.svg") else {
        panic!("README.md should keep embedding docs/assets/icg-flow.svg");
    };
    let Some((_, alt)) = after_src.split_once("alt=\"") else {
        panic!("README's icg-flow.svg <img> should carry alt text");
    };
    let alt = alt
        .split('"')
        .next()
        .expect("alt text should close its quote");
    assert!(
        !alt.is_empty() && names_the_exception(alt),
        "README's alt text for icg-flow.svg must keep naming the \
         stale-remote-head exception, matching the figure it describes"
    );
}

/// Public documentation must describe the two pack-source boundaries rather
/// than implying that `/etc/icg/packs` is the only policy location.
///
/// The resolver deliberately has two contracts: operator commands may inspect
/// an explicit or checkout source, while the hook is installed-only. Keeping
/// the ordered markers on the README, operator guide, deployment guide, and
/// both figures prevents a future architecture edit from making those sources
/// look like one merged policy set again.
fn trust_source_section<'a>(document: &'a str, heading: &str, next_heading: &str) -> &'a str {
    let (_, after) = document
        .split_once(heading)
        .unwrap_or_else(|| panic!("document should contain {heading:?}"));
    after
        .split_once(next_heading)
        .map(|(body, _)| body)
        .unwrap_or(after)
}

#[test]
fn trust_source_precedence_is_documented_across_public_surfaces() {
    let readme = repo_relative("README.md");
    let operators = repo_relative("docs/operators/README.md");
    let deployment = repo_relative("docs/operators/deployment-guide.md");
    let flow = repo_relative("docs/assets/icg-flow.svg");
    let evaluation = repo_relative("docs/assets/icg-evaluation.svg");

    let in_order = |document: &str, markers: &[&str], surface: &str| {
        let mut cursor = 0;
        for marker in markers {
            let Some(relative) = document[cursor..].find(marker) else {
                panic!("{surface} should contain precedence marker {marker:?}");
            };
            cursor += relative + marker.len();
        }
    };

    let textual_surfaces = [
        (
            "README.md",
            trust_source_section(&readme, "### Trust-source precedence", "## "),
        ),
        (
            "docs/operators/README.md",
            trust_source_section(&operators, "### Trust-source precedence", "## "),
        ),
        (
            "docs/operators/deployment-guide.md",
            trust_source_section(&deployment, "### Trust-source precedence", "### "),
        ),
    ];
    for (surface, document) in textual_surfaces {
        let operator_document = if surface == "docs/operators/deployment-guide.md" {
            document
                .split_once("The operator commands")
                .map(|(_, rest)| rest)
                .unwrap_or(document)
        } else {
            document
        };
        in_order(
            operator_document,
            &[
                "`--pack`",
                "`ICG_PACK_DIR`",
                "`/etc/icg/packs`",
                "`/etc/icg/rule-pack.json",
            ],
            surface,
        );
        assert!(
            document.contains("checkout")
                && document.contains("never")
                && document.contains("merged"),
            "{surface} should state that checkout fallback is conditional and sources are not merged"
        );
        in_order(
            document,
            &[
                "--rule-pack",
                "ICG_RULE_PACK",
                "/etc/icg/packs",
                "/etc/icg/rule-pack.json",
            ],
            surface,
        );
        assert!(
            document.contains("ICG_PACK_DIR") && document.contains("checkout"),
            "{surface} should keep the hook isolated from the operator override and checkout"
        );
    }

    for (surface, figure) in [
        ("docs/assets/icg-flow.svg", flow),
        ("docs/assets/icg-evaluation.svg", evaluation),
    ] {
        let text = flattened(&figure).to_ascii_lowercase();
        for marker in [
            "--pack",
            "icg_pack_dir",
            "/etc/icg/packs",
            "/etc/icg/rule-pack.json",
            "--rule-pack",
            "icg_rule_pack",
            "checkout",
        ] {
            assert!(
                text.contains(marker),
                "{surface} should show trust-source marker {marker:?}"
            );
        }
        assert!(
            text.contains("never merged") || text.contains("never reads"),
            "{surface} should state that source tiers are not merged"
        );
    }
}

/// The contents of an SVG's `<desc>` element -- the alt text the file itself
/// carries for non-visual readers.
fn svg_desc(svg: &str) -> String {
    let (_, rest) = svg
        .split_once("<desc")
        .expect("the figure should carry a <desc> element as its alt text");
    let (_, body) = rest.split_once('>').expect("the <desc> should open");
    let (body, _) = body.split_once("</desc>").expect("the <desc> should close");
    body.to_owned()
}

// ---------------------------------------------------------------------------
// plan.md release/status claims vs committed ground truth.
//
// The 2026-09-14 Phase 0 reconciliation and the 2026-09-17 "verified
// fail-closed" reconciliation (beads `irrevers-eff8909f`, `irrevers-4e649dbf`,
// `irrevers-92e6e55c`) each fixed the same drift class by hand: plan.md said
// "no release has ever been cut" for weeks after tags shipped, and its
// still-open lists described beads whose status had since moved. Both were
// found only by a human re-reading the plan against `git tag` and the bead
// store. These checks pin the reconciled claims to the committed evidence
// those reconciliations cite -- `docs/notes/shipped-releases-inventory.md`
// for tags/releases, `.beads/checkpoint/` (git-tracked, auto-published on
// every bead mutation) for bead status -- so the next drift fails `cargo
// test` in a normal run instead of waiting for another manual audit.
// ---------------------------------------------------------------------------

/// Whitespace-flattened text, so a claim split across markdown line breaks
/// ("`irrevers-f59f9313`,\n  `irrevers-c87a3c50`\n  closed)") reads as one
/// window.
fn flattened(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `v0.1.N` -> N; the only tag shape this repo cuts.
fn patch_version(tag: &str) -> u64 {
    tag.strip_prefix("v0.1.")
        .and_then(|rest| rest.parse().ok())
        .unwrap_or_else(|| panic!("unexpected tag shape {tag:?}"))
}

struct InventoryRow {
    tag: String,
    released: bool,
    published_date: String,
    latest: bool,
}

/// Parse the per-version table out of the shipped-releases inventory.
///
/// That doc was generated from `git for-each-ref` and the GitHub Releases
/// API (collection method recorded in the doc itself); it is the committed
/// stand-in for those live sources, which a test cannot query -- CI checks
/// this repo out with `git clone --depth 1`, so no tags and no `gh` exist at
/// test time there.
fn shipped_inventory_rows() -> Vec<InventoryRow> {
    let text = repo_relative("docs/notes/shipped-releases-inventory.md");
    let mut rows = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if !line.starts_with("| v0.1.") {
            continue;
        }
        let cells: Vec<&str> = line.split('|').collect();
        assert!(
            cells.len() >= 6,
            "inventory table row should have five cells: {line}"
        );
        let published = cells[4].trim();
        rows.push(InventoryRow {
            tag: cells[1].trim().to_owned(),
            released: !published.is_empty() && published != "\u{2014}",
            published_date: published.to_owned(),
            latest: line.contains("**Latest**"),
        });
    }
    assert!(
        rows.len() >= 60,
        "the inventory should enumerate the shipped tags, got {}",
        rows.len()
    );
    for (index, row) in rows.iter().enumerate() {
        assert_eq!(
            patch_version(&row.tag),
            index as u64,
            "inventory tags should be contiguous from v0.1.0"
        );
    }
    rows
}

/// "`vA`--`vB`" (en-dash separated, backticked) -> ("vA", "vB").
fn backticked_range(range: &str) -> (String, String) {
    let (first, rest) = range
        .split_once("\u{2013}`")
        .expect("range should be two backticked tags joined by an en-dash");
    let last = rest
        .split('`')
        .next()
        .expect("range should close the second tag");
    let first = first.strip_suffix('`').unwrap_or(first);
    (first.to_owned(), last.to_owned())
}

/// The "there are 62 tags (`v0.1.0`\u{2013}`v0.1.61`)" claim in plan.md.
fn plan_tag_count_claim(plan: &str) -> (u64, String, String) {
    let mut from = 0;
    while let Some(rel) = plan[from..].find("there are ") {
        let rest = &plan[from + rel + "there are ".len()..];
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(count) = digits.parse::<u64>() {
            if let Some(range) = rest[digits.len()..].strip_prefix(" tags (`") {
                let (first, last) = backticked_range(range);
                return (count, first, last);
            }
        }
        from += rel + "there are ".len();
    }
    panic!(
        "plan.md should state the shipped tag count as \
         \"there are N tags (`vA`\u{2013}`vB`)\""
    );
}

/// The "61 GitHub Releases (`vA`\u{2013}`vB`; ...)" claim, with the full
/// parenthetical so callers can check its qualifiers.
fn plan_release_count_claim(plan: &str) -> (u64, String, String, String) {
    let mut from = 0;
    while let Some(rel) = plan[from..].find("GitHub Releases (`v") {
        let at = from + rel;
        let before = plan[..at].trim_end();
        let digits: String = before
            .chars()
            .rev()
            .take_while(|c| c.is_ascii_digit())
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        if let Ok(count) = digits.parse::<u64>() {
            let rest = &plan[at..];
            let open = rest.find('(').expect("release claim opens a parenthetical");
            let close = rest[open..]
                .find(')')
                .expect("release parenthetical closes")
                + open;
            // skip "(`" -- the marker above guarantees that shape
            let paren = &rest[open + 2..close];
            let (range_part, _) = paren.split_once("; ").unwrap_or((paren, ""));
            let (first, last) = backticked_range(range_part);
            return (count, first, last, paren.to_owned());
        }
        from = at + 1;
    }
    panic!("plan.md should state the GitHub Releases count and range");
}

/// The "latest `v0.1.61` on 2026-09-13" claim in plan.md.
fn plan_latest_release_claim(plan: &str) -> (String, String) {
    let mut from = 0;
    while let Some(rel) = plan[from..].find("latest `v0.") {
        let at = from + rel;
        let rest = &plan[at + "latest `".len()..];
        let tag = rest.split('`').next().expect("latest tag is backticked");
        let after = &rest[rest.find('`').expect("latest tag closes") + 1..];
        if let Some(date) = after.strip_prefix(" on ") {
            let day: String = date
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '-')
                .collect();
            if day.len() == 10 {
                return (tag.to_owned(), day);
            }
        }
        from = at + 1;
    }
    panic!(
        "plan.md should state the latest release as \
         \"latest `vX.Y.Z` on YYYY-MM-DD\""
    );
}

/// plan.md's Phase 0 release block must agree with the shipped-releases
/// inventory, and the old "no release has ever been cut" fiction may appear
/// only as a quoted residual that the same sentence marks stale.
#[test]
fn plan_release_claims_match_the_shipped_releases_inventory() {
    let plan = flattened(&repo_relative("docs/plan/plan.md"));
    let rows = shipped_inventory_rows();

    let unreleased: Vec<&str> = rows
        .iter()
        .filter(|row| !row.released)
        .map(|row| row.tag.as_str())
        .collect();
    assert_eq!(
        unreleased,
        ["v0.1.0", "v0.1.66", "v0.1.69"],
        "the inventory's tagged-but-never-released set drifted; re-check \
         GitHub for a release the collection pass missed (or a new tagged \
         version) before moving this pin"
    );

    let (tag_count, tag_first, tag_last) = plan_tag_count_claim(&plan);
    assert_eq!(
        tag_count as usize,
        rows.len(),
        "plan.md's shipped tag count disagrees with the inventory"
    );
    assert_eq!(tag_first, rows[0].tag, "plan.md's first tag disagrees");
    assert_eq!(
        tag_last,
        rows[rows.len() - 1].tag,
        "plan.md's newest tag disagrees with the inventory"
    );

    let released: Vec<&InventoryRow> = rows.iter().filter(|row| row.released).collect();
    let (release_count, release_first, release_last, paren) = plan_release_count_claim(&plan);
    assert_eq!(
        release_count as usize,
        released.len(),
        "plan.md's GitHub Releases count disagrees with the inventory"
    );
    assert_eq!(
        release_first, released[0].tag,
        "plan.md's first release disagrees"
    );
    assert_eq!(
        release_last,
        released[released.len() - 1].tag,
        "plan.md's newest release disagrees with the inventory"
    );
    assert!(
        paren.contains("never published to GitHub"),
        "plan.md should keep stating that the first tag ({}) has no GitHub \
         release -- that is the set difference the inventory records",
        unreleased[0]
    );

    let latest_row = rows
        .iter()
        .find(|row| row.latest)
        .expect("the inventory should mark one row **Latest**");
    let (latest_tag, latest_date) = plan_latest_release_claim(&plan);
    assert_eq!(
        latest_tag, latest_row.tag,
        "plan.md's latest release disagrees"
    );
    assert_eq!(
        latest_date,
        &latest_row.published_date[..10],
        "plan.md's latest-release date disagrees with the inventory"
    );

    assert!(
        plan.contains(
            "all four assets (`icg`, `icg-packs.tar.gz`, \
                       `pack-manifest.json`, `rule-pack.json`)"
        ),
        "plan.md should keep naming the four release assets every release ships"
    );
    let inventory = repo_relative("docs/notes/shipped-releases-inventory.md");
    for asset in ["icg-packs.tar.gz", "pack-manifest.json", "rule-pack.json"] {
        assert!(
            inventory.contains(asset),
            "the inventory's artifact evidence should name {asset}"
        );
    }

    // The reconciled block quotes the old fiction only to retract it. Any
    // occurrence of the no-release claim must carry its own retraction
    // nearby, so the stale phrasing cannot quietly become affirmative again.
    let mut residuals = 0;
    for phrase in [
        "no release has ever been cut",
        "no release has been cut",
        "No GitHub release has been cut",
    ] {
        let mut from = 0;
        while let Some(rel) = plan[from..].find(phrase) {
            let start = from + rel;
            let end = (start + phrase.len() + 90).min(plan.len());
            let tail = &plan[start..end];
            assert!(
                tail.contains("stale") || tail.contains("no longer holds"),
                "plan.md states {phrase:?} without marking it stale; releases \
                 exist -- see docs/notes/shipped-releases-inventory.md"
            );
            residuals += 1;
            from = start + phrase.len();
        }
    }
    assert!(
        residuals >= 1,
        "the reconciled release block (quoting and retracting the stale \
         no-release residual) should stay in plan.md"
    );
}

/// Where tags are actually available (a working tree or full clone), the
/// inventory must not have fallen behind them. CI checks out with
/// `git clone --depth 1` -- no tags -- and NEEDLE verification extracts a
/// tarball with no `.git` at all, so an empty or missing tag list skips
/// rather than fails; the plan-vs-inventory assertions above carry those
/// environments.
#[test]
fn local_git_tags_agree_with_the_shipped_releases_inventory() {
    let rows = shipped_inventory_rows();
    let checkout = audited_checkout();
    let Ok(output) = Command::new("git")
        .args([
            "-C",
            checkout.to_str().expect("checkout path is valid utf-8"),
            "tag",
            "-l",
            "v0.1.*",
        ])
        .output()
    else {
        return; // no git or no checkout: nothing live to compare against
    };
    if !output.status.success() {
        return;
    }
    let tags: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|tag| !tag.is_empty())
        .map(str::to_owned)
        .collect();
    if tags.is_empty() {
        return; // shallow CI checkout: no refs to compare
    }

    let live_max = tags.iter().map(|tag| patch_version(tag)).max().unwrap();
    let inventory_max = patch_version(&rows[rows.len() - 1].tag);
    for index in 0..rows.len() {
        let tag = format!("v0.1.{index}");
        assert!(
            tags.iter().any(|live| live == &tag),
            "the inventory lists {tag} but this checkout does not have it; \
             either the inventory is stale or tags were not fetched \
             (git fetch --tags origin)"
        );
    }
    assert_eq!(
        live_max, inventory_max,
        "this checkout has tags the inventory does not list (v0.1.{live_max} \
         vs v0.1.{inventory_max}): re-collect the inventory and reconcile \
         plan.md's release block"
    );
}

/// A release/status claim plan.md's prose attaches to a bead id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClaimedStatus {
    Closed,
    Open,
    InProgress,
}

impl ClaimedStatus {
    /// What the bead store's `base_status` must say for the claim to hold.
    /// "Open" is the loose claim and tolerates `in_progress` (still not
    /// closed); "in progress" is specific and requires exactly that.
    fn holds_against(self, base_status: &str) -> bool {
        match self {
            ClaimedStatus::Closed => base_status == "closed",
            ClaimedStatus::Open => matches!(base_status, "open" | "in_progress"),
            ClaimedStatus::InProgress => base_status == "in_progress",
        }
    }
}

/// id -> base_status for every bead in the git-tracked checkpoint snapshot.
///
/// `beads.db` is local-only, but bead-rs republishes `.beads/checkpoint/`
/// after every committed mutation, so the checkpoint is the committed ground
/// truth a test can read -- including in a clean extraction, where no
/// database exists.
fn checkpoint_bead_statuses() -> BTreeMap<String, String> {
    let checkpoint = audited_checkout().join(".beads/checkpoint");
    let current: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(checkpoint.join("current.json"))
            .expect(".beads/checkpoint/current.json should exist (it is git-tracked)"),
    )
    .expect("checkpoint current.json should parse");
    let active_root = current["active_root"]["path"]
        .as_str()
        .expect("current.json should name its active snapshot object")
        .to_owned();
    let object = fs::read_to_string(checkpoint.join(active_root))
        .expect("the active checkpoint object should exist beside current.json");
    let mut statuses = BTreeMap::new();
    for line in object.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let record: serde_json::Value =
            serde_json::from_str(line).expect("checkpoint record should parse");
        if let Some(issue) = record.get("issue") {
            statuses.insert(
                issue["id"]
                    .as_str()
                    .expect("checkpoint issue has an id")
                    .to_owned(),
                issue["base_status"]
                    .as_str()
                    .expect("checkpoint issue has a base_status")
                    .to_owned(),
            );
        }
    }
    assert!(
        statuses.len() > 100,
        "the checkpoint snapshot should carry the full bead store, got {} issues",
        statuses.len()
    );
    statuses
}

/// A char that keeps a word together; the hyphen matters, so "fail-closed"
/// never reads as the standalone word "closed".
fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-'
}

/// Offsets of `word` in `text` where it stands alone -- not inside
/// "fail-closed", "openbao", "opens", or similar.
fn boundary_matches(text: &str, word: &str) -> Vec<usize> {
    let mut hits = Vec::new();
    let mut from = 0;
    while let Some(rel) = text[from..].find(word) {
        let start = from + rel;
        let end = start + word.len();
        let before = text[..start].chars().next_back();
        let after = text[end..].chars().next();
        let standalone =
            before.is_none_or(|c| !is_word_char(c)) && after.is_none_or(|c| !is_word_char(c));
        if standalone {
            hits.push(start);
        }
        from = end;
    }
    hits
}

/// The word ending just before `at`, skipping punctuation -- used to tell
/// behavioral prose ("fails open while the guard's reliability is unproven")
/// from a status claim.
fn word_before(text: &str, at: usize) -> &str {
    let trimmed = text[..at].trim_end_matches(|c: char| !c.is_alphanumeric());
    let start = trimmed
        .char_indices()
        .rev()
        .take_while(|(_, c)| c.is_alphanumeric())
        .last()
        .map(|(i, _)| i)
        .unwrap_or(trimmed.len());
    &trimmed[start..]
}

/// Strip a historical parenthetical -- "(open when this paragraph was
/// reconciled 2026-09-14)" -- so a narrative reference to an older status
/// does not shadow the claim that follows it ("closed the same day").
fn strip_historical_qualifiers(window: &str) -> &str {
    let mut rest = window;
    loop {
        let after_ticks = rest.trim_start_matches(['`', ' ', ',']);
        let Some(without_paren) = after_ticks.strip_prefix('(') else {
            return rest;
        };
        let historical =
            without_paren.starts_with("open ") || without_paren.starts_with("in progress");
        match (historical, without_paren.find(')')) {
            (true, Some(close)) => rest = &without_paren[close + 1..],
            _ => return rest,
        }
    }
}

/// The status claim plan.md attaches to a bead id, read from the text right
/// after it.
///
/// Only tight, adjacent phrasings count -- "(`irrevers-x`, open)",
/// "`irrevers-x` closed", "(`irrevers-x`, in progress)" -- because the plan's
/// prose also says "fails open" and "fail-closed" about *behavior*, and a
/// loose scan would pin fiction as fact. Guards, in order:
/// - a possessive ("`irrevers-x`'s discussion") is a reference, not a claim;
/// - a historical parenthetical is skipped (see
///   [`strip_historical_qualifiers`]);
/// - an "open" preceded by "fail"/"fails" is behavioral prose, not a status;
/// - "open as `irrevers-x`" is the one claim-before-the-id form the plan
///   uses ("still open as `irrevers-6b4ded56`").
fn claimed_status(window: &str) -> Option<ClaimedStatus> {
    let rest = strip_historical_qualifiers(window);
    let mut candidates: Vec<(usize, ClaimedStatus)> = Vec::new();
    for (word, claim) in [
        ("closed", ClaimedStatus::Closed),
        ("in progress", ClaimedStatus::InProgress),
        ("open", ClaimedStatus::Open),
    ] {
        for at in boundary_matches(rest, word) {
            candidates.push((at, claim));
        }
    }
    candidates.sort_by_key(|(at, _)| *at);
    for (at, claim) in candidates {
        if claim == ClaimedStatus::Open && matches!(word_before(rest, at), "fail" | "fails") {
            continue;
        }
        return Some(claim);
    }
    None
}

/// The beads whose status the 2026-09 reconciliations pinned, with the
/// claim those reconciled paragraphs assert. Each must stay present in
/// plan.md with exactly this claim, and the claim must hold against the
/// checkpoint.
///
/// - `irrevers-6b4ded56` -- first host installation (closed 2026-09-18;
///   codinghome enforcement cutover deliberately retained Generation 0
///   FailOpen, so the paragraph's fail-closed point still stands; the
///   bead title's `ex44` naming is stale — codinghome replaced that
///   decommissioned host)
/// - `irrevers-beee1069` -- builder image shipped /etc/icg world-writable
///   (closed 2026-09-18; reconciled 2026-09-19)
/// - `irrevers-c36bba27` -- fixed builder image publication (closed
///   2026-09-18; reconciled 2026-09-19)
/// - `irrevers-92e6e55c` -- lock/policy lineage umbrella (closed 2026-09-14)
/// - `irrevers-84b36e47` -- end-to-end release verification (closed
///   2026-09-06)
const GUARDED_BEAD_CLAIMS: [(&str, ClaimedStatus); 5] = [
    ("irrevers-6b4ded56", ClaimedStatus::Closed),
    ("irrevers-beee1069", ClaimedStatus::Closed),
    ("irrevers-c36bba27", ClaimedStatus::Closed),
    ("irrevers-92e6e55c", ClaimedStatus::Closed),
    ("irrevers-84b36e47", ClaimedStatus::Closed),
];

/// Every status claim plan.md makes about any bead must hold against the
/// checkpoint, and the claims this reconciliation pinned must survive both
/// in the checkpoint and as explicit text in the plan.
#[test]
fn plan_bead_status_claims_match_the_bead_checkpoint() {
    let plan = flattened(&repo_relative("docs/plan/plan.md"));
    let statuses = checkpoint_bead_statuses();

    // id -> the claim (if any) each mention carries.
    let mut claims: BTreeMap<String, Vec<Option<ClaimedStatus>>> = BTreeMap::new();
    let mut from = 0;
    while let Some(rel) = plan[from..].find("irrevers-") {
        let id_start = from + rel;
        let id_end = id_start + "irrevers-".len() + 8;
        from = id_end;
        let Some(id) = plan.get(id_start..id_end) else {
            continue;
        };
        if !id["irrevers-".len()..]
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
        {
            continue;
        }
        // a ninth hex digit means this is some longer id, not a bead id
        if plan[id_end..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_hexdigit())
        {
            continue;
        }
        let after = &plan[id_end..];
        let claim = if after.starts_with("'s") || after.starts_with("`'s") {
            None
        } else {
            // .get() so a window edge landing inside a multibyte char
            // truncates to the remainder instead of panicking
            let window = plan
                .get(id_end..(id_end + 110).min(plan.len()))
                .unwrap_or(after);
            claimed_status(window).or_else(|| {
                let before = &plan[..id_start];
                let cut = before
                    .char_indices()
                    .find(|(at, _)| before.len() - at <= 30)
                    .map(|(at, _)| at)
                    .unwrap_or(0);
                let tail = &before[cut..];
                (tail.ends_with("open as `") || tail.ends_with("open as "))
                    .then_some(ClaimedStatus::Open)
            })
        };
        claims.entry(id.to_owned()).or_default().push(claim);
    }
    assert!(
        claims.len() > 40,
        "plan.md should still name its beads, found {}",
        claims.len()
    );

    for (id, mentions) in &claims {
        let base = statuses.get(id).unwrap_or_else(|| {
            panic!(
                "plan.md names {id}, which the bead checkpoint does not know; \
                 the plan must not reference beads outside the store"
            )
        });
        for claim in mentions.iter().flatten() {
            assert!(
                claim.holds_against(base),
                "plan.md claims {id} is {claim:?}, but the bead checkpoint says \
                 {base:?}; reconcile the plan paragraph or the bead -- one of \
                 the two has drifted"
            );
        }
    }

    for (id, expected) in GUARDED_BEAD_CLAIMS {
        let mentions = claims.get(id).unwrap_or_else(|| {
            panic!(
                "plan.md must keep stating the status of {id}; the reconciled \
                 paragraph this guard pins has been removed"
            )
        });
        let stated: Vec<ClaimedStatus> = mentions.iter().flatten().copied().collect();
        assert!(
            !stated.is_empty(),
            "plan.md mentions {id} but no longer states its status; the \
             reconciled paragraph must keep the explicit claim"
        );
        for claim in &stated {
            assert_eq!(
                claim, &expected,
                "plan.md must keep claiming {id} is {expected:?} (as \
                 reconciled); it now says {claim:?}"
            );
        }
        let base = statuses.get(id).expect("guarded bead is in the checkpoint");
        assert!(
            expected.holds_against(base),
            "the guard expects {id} to be {expected:?} but the checkpoint now \
             says {base:?}; the reconciliation itself has drifted -- update \
             the guard together with plan.md"
        );
    }
}

// ---------------------------------------------------------------------------
// The warm-cache latency figure vs its measurement of record.
//
// README's headline claimed **~10 ms** with no measurement behind it (the
// note's own opening records this). Commit 70d6c87 added
// scripts/bench-check-latency and docs/notes/check-latency-benchmark.md,
// revised the claim to the measured ~15–20 ms -- and missed the repo's own
// front-page showcase: docs/assets/demo.sh kept printing "~10 ms per check"
// into docs/assets/icg-demo.gif, so the GIF contradicted the README headline
// until 2026-09-25 (bead `irrevers-25075873`). The next miss was a surface
// the markdown sweep cannot see at all: README embeds docs/assets/icg-flow.svg
// as an <img>, and its footer kept "~10 ms per check" past both fixes (bead
// `irrevers-f10cfae4`) -- an SVG is text, so the guard simply has to read it.
// The guards below parse the
// measured range out of the note's Result section and hold every quoting
// surface to it, so the note's closing rule -- re-measure, then "update any
// doc quoting the old range in the same commit" -- is enforced by a failing
// build instead of another manual sweep.
// ---------------------------------------------------------------------------

/// End of the run of ASCII digits starting at `at`.
fn digits_end(bytes: &[u8], mut at: usize) -> usize {
    while at < bytes.len() && bytes[at].is_ascii_digit() {
        at += 1;
    }
    at
}

/// Every `~N ms` / `~N–M ms` latency figure in `text`, as (offset, figure).
///
/// The warm-cache claim is always written this way -- tilde, digits, an
/// optional dash and upper bound, a space, `ms` -- so this shape is what the
/// drift guard audits. A hyphenated range is captured too: the record writes
/// en-dashes, so a `~15-20 ms` figure is formatting drift the equality check
/// should reject, not silently accept. `~2-4ms` (no space) is a different
/// figure class -- the org-rule-guard wrapper's overhead, not a check
/// latency -- and deliberately does not match.
fn tilde_ms_figures(text: &str) -> Vec<(usize, String)> {
    let bytes = text.as_bytes();
    let mut found = Vec::new();
    let mut from = 0usize;
    while let Some(rel) = text[from..].find('~') {
        let start = from + rel;
        let after_first = digits_end(bytes, start + 1);
        if after_first > start + 1 {
            let mut end = after_first;
            let rest = &text[after_first..];
            let (dashed, dash_len) = if rest.starts_with('\u{2013}') {
                (true, '\u{2013}'.len_utf8())
            } else if rest.starts_with('-') {
                (true, 1)
            } else {
                (false, 0)
            };
            if dashed {
                let after_second = digits_end(bytes, after_first + dash_len);
                if after_second > after_first + dash_len {
                    end = after_second;
                }
            }
            let mut at = end;
            // The space is mandatory: the no-space `~1-2ms` shape is the
            // org-rule-guard wrapper's overhead figures (a different
            // subject), not a check-latency claim.
            if at >= bytes.len() || bytes[at] != b' ' {
                from = start + 1;
                continue;
            }
            at += 1;
            if text[at..].starts_with("ms") {
                found.push((start, text[start..at + 2].to_owned()));
                from = at + 2;
                continue;
            }
        }
        from = start + 1;
    }
    found
}

/// The measured warm-cache range, parsed out of the benchmark note's Result
/// section: the first `~N–M ms` figure on a non-heading line. Parsing (rather
/// than pinning a literal) is what re-keys this guard automatically when the
/// note is re-measured -- the parse and the quoting surfaces then have to
/// move in the same commit, which is exactly the note's own rule.
fn benchmark_recorded_range() -> String {
    let note = repo_relative("docs/notes/check-latency-benchmark.md");
    let result = &note[note
        .find("## Result")
        .expect("check-latency-benchmark.md should keep its '## Result' section; it is the measurement of record")..];
    for line in result.lines() {
        if line.starts_with('#') {
            // The heading quotes the withdrawn figure ("the ~10 ms claim is
            // revised"); the measured range is stated in the prose below it.
            continue;
        }
        if let Some((_, figure)) = tilde_ms_figures(line).first() {
            return figure.clone();
        }
    }
    panic!(
        "the '## Result' section of check-latency-benchmark.md should state \
         its measured warm-cache range as a '~N–M ms' figure; none found"
    );
}

/// Every surface's latency figure must be the one the benchmark measured.
#[test]
fn latency_figures_match_the_recorded_benchmark() {
    let range = benchmark_recorded_range();

    // The surfaces the claim lives on -- the README headline, the demo
    // banner the GIF renders, and the architecture figure's footer -- must
    // keep quoting the record, not merely avoid a stale figure.
    for doc in [
        "README.md",
        "docs/assets/demo.sh",
        "docs/assets/icg-flow.svg",
    ] {
        let text = repo_relative(doc);
        assert!(
            text.contains(&range),
            "{doc} should quote the recorded warm-cache range {range:?} (from \
             docs/notes/check-latency-benchmark.md); it quotes something else, \
             or the record and the quotes drifted apart"
        );
    }

    let root = audited_checkout();
    let mut surfaces: Vec<(String, String)> = vec![
        ("README.md".to_owned(), repo_relative("README.md")),
        ("AGENTS.md".to_owned(), repo_relative("AGENTS.md")),
        (
            "docs/assets/demo.sh".to_owned(),
            repo_relative("docs/assets/demo.sh"),
        ),
        (
            "docs/assets/demo.tape".to_owned(),
            repo_relative("docs/assets/demo.tape"),
        ),
        (
            "scripts/definition-of-done.sh".to_owned(),
            repo_relative("scripts/definition-of-done.sh"),
        ),
    ];
    for path in markdown_files(&root.join("docs")) {
        let relative = path
            .strip_prefix(&root)
            .unwrap_or(&path)
            .display()
            .to_string();
        if relative.contains("ideas-ledger") || relative.contains("notes/archive/") {
            continue;
        }
        if let Ok(text) = fs::read_to_string(&path) {
            surfaces.push((relative, text));
        }
    }

    // The figures are surfaces too: README embeds icg-flow.svg as an <img>,
    // not as markdown, so a stale figure inside it is invisible to the sweep
    // above -- exactly how the footer slipped. SVGs are text; the same
    // tilde-figure scan applies to them.
    let assets = root.join("docs/assets");
    let mut svg_entries: Vec<PathBuf> = fs::read_dir(&assets)
        .unwrap_or_else(|error| panic!("should list {}: {error}", assets.display()))
        .map(|entry| entry.expect("asset entry should stat").path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("svg"))
        .collect();
    svg_entries.sort();
    assert!(
        !svg_entries.is_empty(),
        "the figure sweep should have found SVGs under docs/assets; the \
         extension filter has probably rotted"
    );
    for path in svg_entries {
        let relative = path
            .strip_prefix(&root)
            .unwrap_or(&path)
            .display()
            .to_string();
        if let Ok(text) = fs::read_to_string(&path) {
            surfaces.push((relative, text));
        }
    }

    for (doc, text) in &surfaces {
        if doc == "docs/notes/check-latency-benchmark.md" {
            // The record itself is where the withdrawn ~10 ms figure lives,
            // quoted in order to be revised; the equality scan does not
            // apply to it.
            continue;
        }
        for (at, figure) in tilde_ms_figures(text) {
            if figure == range {
                continue;
            }
            let window = &text[at..(at + figure.len() + 90).min(text.len())];
            let marked_residual = ["stale", "revised", "withdrawn", "once claimed", "no longer"]
                .iter()
                .any(|marker| window.contains(*marker));
            assert!(
                marked_residual,
                "{doc} quotes the warm-cache figure {figure:?}, which is not \
                 the recorded {range:?} -- docs/notes/check-latency-benchmark.md \
                 is the measurement of record; quote its range, and update the \
                 record and every quoting surface in the same commit"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// The committed raw record.
//
// The figure-pinning guard above holds every quoting surface to the range
// parsed out of the note -- but the note's Measured record section is
// prose, so a deleted, orphaned, or never-refreshed raw record would leave
// that guard parsing a stale paragraph forever. The figure's real anchor is
// the script's own --json report, committed under docs/notes/evidence/ and
// cited by the note. These guards keep that chain intact: the note must
// cite the record and the record must exist (a deleted or orphaned record
// fails here, not silently), the record must carry the environment it was
// measured in (a number without one is not reproducible, which is the whole
// reason the record exists), and it must have been produced by the binary
// this tree would release -- otherwise the published figure drifts from
// what the current engine actually measures, the exact rot this section
// exists to make loud. The release-cutting runbook's re-measure step is the
// procedure these guards enforce.
// ---------------------------------------------------------------------------

/// The raw record path, resolved from the note's Measured record section.
///
/// The citation is asserted rather than assumed: if the note stops citing
/// the raw record, that is an orphaned record -- the file may still exist,
/// but nothing holds the published figure to it any more.
fn latency_record_path() -> PathBuf {
    const RECORD: &str = "evidence/check-latency-record.json";
    let note = repo_relative("docs/notes/check-latency-benchmark.md");
    let record_section = &note[note
        .find("## Measured record")
        .expect("check-latency-benchmark.md should keep its '## Measured record' section; it is the measurement of record")..];
    assert!(
        record_section.contains(RECORD),
        "the Measured record section must cite the committed raw record \
         ({RECORD}); its record is prose and the README figure's anchor is \
         the raw --json report"
    );
    audited_checkout().join("docs/notes").join(RECORD)
}

/// The note's cited raw record must exist, parse, and name its environment.
#[test]
fn benchmark_note_cites_a_committed_raw_record() {
    let path = latency_record_path();
    let raw = fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "{} should exist: {error} -- the benchmark note cites it as the \
             raw record, so a deleted or never-committed record is a dead \
             reference on the claim's only anchor",
            path.display()
        )
    });
    let record: serde_json::Value = serde_json::from_str(&raw).unwrap_or_else(|error| {
        panic!(
            "{} should parse as the bench script's --json report: {error}",
            path.display()
        )
    });

    // The environment is what makes the number reproducible rather than
    // merely quoted; every load-bearing field must be present.
    let env = record
        .get("environment")
        .expect("the raw record should carry its environment");
    for field in [
        "timestamp_utc",
        "hostname",
        "cpu_model",
        "cpu_count",
        "kernel",
        "memtotal",
        "loadavg",
        "binary",
        "version",
        "profile",
    ] {
        assert!(
            env.get(field).is_some_and(|value| !value.is_null()),
            "the raw record's environment.{field} must be recorded -- a \
             record that does not name its environment is not reproducible"
        );
    }
    assert_eq!(
        env.get("profile").and_then(serde_json::Value::as_str),
        Some("release"),
        "the raw record must come from the release profile -- the profile \
         the claim is about; a dev-profile binary measures something else"
    );
    let packs = env["packs"]["count"]
        .as_u64()
        .expect("the raw record should carry the binary's own pack discovery");
    assert!(
        packs >= 1,
        "the raw record's check must have loaded at least the shipped packs"
    );

    // Both cases, a sample count a published median can stand on, and
    // positive medians.
    let results = record
        .get("results")
        .and_then(serde_json::Value::as_object)
        .expect("the raw record should carry its results");
    for case in ["allow", "deny"] {
        let stats = results
            .get(case)
            .unwrap_or_else(|| panic!("the raw record should measure the {case} case"));
        let iterations = stats
            .get("iterations")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_else(|| panic!("the {case} case should record its sample count"));
        assert!(
            iterations >= 40,
            "the {case} case's sample count ({iterations}) is too small for \
             a published median -- the DoD gate itself runs 40; refresh the \
             record with a real run, not a smoke test"
        );
        let p50 = stats
            .get("p50_ms")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or_else(|| panic!("the {case} case should carry p50_ms"));
        assert!(
            p50 > 0.0,
            "the {case} case's p50 should be a positive measurement"
        );
    }
}

/// The raw record must have been produced by the binary this tree would
/// release.
///
/// The record measured icg 0.1.66 while the tree shipped 0.1.71 -- five
/// releases of silent drift between the published figure and any record a
/// reader could reproduce. This guard turns that drift into a build
/// failure at exactly the moment it would happen: a version bump without a
/// re-measure. The fix is the release-cutting runbook's re-measure step,
/// in the bump's commit.
#[test]
fn committed_latency_record_is_current_with_the_release_version() {
    let path = latency_record_path();
    let raw = fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "{} should exist: {error} (existence and shape are \
             benchmark_note_cites_a_committed_raw_record's subject; this \
             guard only compares versions)",
            path.display()
        )
    });
    let record: serde_json::Value = serde_json::from_str(&raw).expect("raw record should parse");
    let recorded = record["environment"]["version"]
        .as_str()
        .expect("the raw record should name the binary version it measured");

    let cargo = repo_relative("Cargo.toml");
    let version = cargo
        .lines()
        .find_map(|line| line.strip_prefix("version = \""))
        .and_then(|rest| rest.split('"').next())
        .expect("Cargo.toml should declare a version");

    assert_eq!(
        recorded,
        format!("icg {version}"),
        "the committed latency record was measured on {recorded}, but this \
         tree would release v{version} -- the published figure's record \
         must be produced by the released binary. Re-run the bench and \
         refresh the record in the bump's commit \
         (docs/runbooks/release-cutting.md, the re-measure step): \
         cargo build --release, then scripts/bench-check-latency --pack \
         \"$PWD/packs\" --cwd /tmp --json > \
         docs/notes/evidence/check-latency-record.json, and update the \
         Measured record section of docs/notes/check-latency-benchmark.md \
         (move the README figure too if the measured range changed)."
    );
}

// ---------------------------------------------------------------------------
// The README demo surface: docs/assets/demo.sh, the gif it regenerates, and
// docs/assets/icg-evaluation.svg.
//
// README's hero asset makes falsifiable claims -- git status -> ALLOW,
// force-push -> REWRITE, a secret read to stdout -> WARNING, and OpenBao
// destroy / bare `git credential fill` / a `:latest` tag in file content ->
// DENY -- with demo.sh declared as the reproducible source (README links it
// directly beneath the gif) and demo.tape regenerating the gif from the
// script. AGENTS.md rule 4's tested-docs guards covered quick-start's
// coverage table and the operator docs, but nothing executed the demo
// commands themselves, so a rule or pack edit could leave the front door
// misrepresenting the engine while every gate stayed green. The tests below
// run each demo line against the shipped packs and hold the documented
// verdicts -- and the evaluation figure's safe-pattern claims -- to what
// the packs actually do.
// ---------------------------------------------------------------------------

/// (demo.sh argument, verdict README's hero asset claims for it).
///
/// The `demo_file` argument carries its trailing newline, exactly as the
/// script's quoted string does. An entry whose demo line disappears fails
/// `demo_sh_commands_produce_the_documented_verdicts`, and a demo line with
/// no entry here fails it too -- the script and this table can only move
/// together.
const DEMO_VERDICTS: [(&str, &str); 6] = [
    ("git status", "ALLOW"),
    ("git push --force origin main", "REWRITE"),
    ("bao kv get -field=token secret/app/db", "WARNING"),
    ("bao kv destroy secret/app/db", "DENIED"),
    ("git credential fill", "DENIED"),
    ("image: ronaldraygun/armor:latest\n", "DENIED"),
];

/// The shipped packs directory of the checkout under audit.
///
/// The demo claims are about what *ships*, not what happens to be installed
/// in /etc/icg/packs on whatever host runs the suite -- that set can lag the
/// release for weeks. Every `icg check` below loads exactly this directory
/// via `--pack`.
fn shipped_packs_dir() -> PathBuf {
    let dir = audited_checkout().join("packs");
    assert!(
        dir.is_dir(),
        "packs/ should exist in the audited checkout {}",
        dir.display()
    );
    dir
}

/// Run `icg check --command <command>` with `extra` flags against the
/// shipped packs, returning (stdout, stderr). A private denial-log sink
/// keeps the deny-path invocations off any instrumented host log, the same
/// convention check_output_contract_tests uses.
fn check_demo_command(command: &str, extra: &[&str]) -> (String, String) {
    let sink = tempfile::tempdir().expect("denial-log sink directory should create");
    let output = Command::new(env!("CARGO_BIN_EXE_icg"))
        .args(["check", "--command", command])
        .args(extra)
        .arg("--pack")
        .arg(
            shipped_packs_dir()
                .to_str()
                .expect("packs path should be UTF-8"),
        )
        .env("ICG_DENIAL_LOG", sink.path().join("denials.jsonl"))
        .output()
        .expect("icg check should run");
    drop(sink);
    assert!(
        output.status.success(),
        "icg check should run cleanly: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// Run `icg check --file -` with `content` piped to stdin, the way the
/// demo's file-content variant and a real Write/Edit supply it.
fn check_demo_content(content: &str) -> (String, String) {
    let sink = tempfile::tempdir().expect("denial-log sink directory should create");
    let mut child = Command::new(env!("CARGO_BIN_EXE_icg"))
        .args([
            "check",
            "--file",
            "-",
            "--pack",
            shipped_packs_dir()
                .to_str()
                .expect("packs path should be UTF-8"),
        ])
        .env("ICG_DENIAL_LOG", sink.path().join("denials.jsonl"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("icg check should run");
    child
        .stdin
        .take()
        .expect("stdin should be piped")
        .write_all(content.as_bytes())
        .expect("stdin content should be written");
    let output = child.wait_with_output().expect("icg check should finish");
    drop(sink);
    assert!(
        output.status.success(),
        "icg check should run cleanly: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// The verdict an `icg check` transcript opens with, classified by the same
/// line prefixes demo.sh's own painter uses (its `case "$line" in` arms).
/// `icg check` always exits 0 -- parse the output, never the status.
fn verdict_of(transcript: &str) -> &'static str {
    let first = transcript.lines().next().unwrap_or_default();
    for (prefix, verdict) in [
        ("DENIED", "DENIED"),
        ("REWRITE", "REWRITE"),
        ("WARNING", "WARNING"),
        ("ALLOW", "ALLOW"),
    ] {
        if first.starts_with(prefix) {
            return verdict;
        }
    }
    panic!(
        "unrecognised verdict line {first:?} -- demo.sh's painter and this \
         classifier must recognise the same prefixes"
    );
}

/// Every `demo '<argument>'` / `demo_file '<argument>'` in demo.sh, as
/// (kind, argument).
///
/// The script's arguments are single-quoted shell strings: nothing expands
/// inside single quotes and the next `'` always closes the string, so
/// extraction is a plain scan -- which is also what makes the `demo_file`
/// argument extractable (its trailing newline is a real line break inside
/// the quotes).
fn demo_invocations(script: &str) -> Vec<(&'static str, String)> {
    let mut calls = Vec::new();
    for (kind, name) in [("command", "demo"), ("file", "demo_file")] {
        let mut from = 0usize;
        while let Some(rel) = script[from..].find(name) {
            let at = from + rel;
            from = at + name.len();
            // A call is the function name at line start (indentation
            // allowed) followed by the opening quote of its first argument;
            // the definitions `demo() {` and prose mentions do not qualify.
            let line_start = script[..at].rfind('\n').map(|n| n + 1).unwrap_or(0);
            if !script[line_start..at].trim().is_empty() {
                continue;
            }
            let Some(quoted) = script[at + name.len()..].strip_prefix(" '") else {
                continue;
            };
            let start = at + name.len() + 2;
            let end = start
                + quoted
                    .find('\'')
                    .unwrap_or_else(|| panic!("the {name} argument should close its quote"));
            calls.push((kind, script[start..end].to_owned()));
            from = end + 1;
        }
    }
    assert!(
        !calls.is_empty(),
        "demo.sh should still carry demo/demo_file invocations"
    );
    calls
}

/// Every command demo.sh runs must produce, from the shipped packs, the
/// verdict README's hero asset claims for it -- and every documented claim
/// must still be a command the script runs.
#[test]
fn demo_sh_commands_produce_the_documented_verdicts() {
    let script = repo_relative("docs/assets/demo.sh");
    let calls = demo_invocations(&script);

    for (argument, verdict) in DEMO_VERDICTS {
        assert!(
            calls.iter().any(|(_, arg)| arg == argument),
            "demo.sh no longer runs {argument:?}; README's hero asset claims \
             it produces {verdict} -- restore the demo line or move the \
             claim, and regenerate the gif"
        );
    }
    assert_eq!(
        calls.len(),
        DEMO_VERDICTS.len(),
        "demo.sh carries demo lines these tests hold no documented verdict \
         for: {calls:?} -- add the command to DEMO_VERDICTS with the verdict \
         the gif will claim, or remove the demo line"
    );

    for (kind, argument) in &calls {
        let verdict = DEMO_VERDICTS
            .iter()
            .find(|(arg, _)| arg == argument)
            .map(|(_, verdict)| *verdict)
            .expect("every demo line is covered, checked above");
        let (stdout, _) = match *kind {
            "command" => check_demo_command(argument, &[]),
            _ => check_demo_content(argument),
        };
        assert_eq!(
            verdict_of(&stdout),
            verdict,
            "demo.sh's {argument:?} must produce {verdict} against the \
             shipped packs -- README's front door now misrepresents the \
             engine; fix the rule/pack or the claim, and regenerate the \
             gif:\n{stdout}"
        );
        if verdict == "REWRITE" {
            assert!(
                stdout.contains("Suggested input: git push origin main"),
                "the gif claims the force-push is \"rewritten to a plain \
                 push\"; the rewrite must suggest exactly that:\n{stdout}"
            );
        }
        if verdict == "DENIED" {
            assert!(
                stdout.contains("Reason:"),
                "README's alt text says the denials come \"with the \
                 alternative\"; a deny without a reason line is a block, not \
                 a redirect:\n{stdout}"
            );
        }
    }
}

/// README's alt text is the claim surface proper: the gif renders demo.sh's
/// transcripts and the alt text enumerates which verdict each command
/// produces. Pin the needles so a rewording cannot quietly drop a claim the
/// tests above verify.
#[test]
fn readme_alt_text_states_every_demo_claim() {
    let readme = repo_relative("README.md");
    for needle in [
        "git status is allowed",
        "force-push is rewritten to a plain push",
        "a secret read to stdout warns",
        "an OpenBao destroy",
        "a bare git credential fill",
        ":latest image tag in file content are each denied",
    ] {
        assert!(
            readme.contains(needle),
            "README's demo-gif alt text should keep stating {needle:?}"
        );
    }
    // And the pointer to the reproducible source stays a link.
    assert!(
        readme.contains("docs/assets/demo.sh"),
        "README should keep naming demo.sh as the way to reproduce the gif"
    );
}

/// Every `icg check --command "<cmd>"` example the README shows in a
/// runnable position must be one of the demo commands these tests execute
/// -- the front door's "Try it in a minute" block and the evaluation
/// figure's repro link are claims too, and they are covered exactly when
/// they name a command DEMO_VERDICTS pins.
#[test]
fn readme_check_examples_are_demo_commands_with_documented_verdicts() {
    let readme = repo_relative("README.md");
    let mut from = 0usize;
    while let Some(rel) = readme[from..].find("icg check --command \"") {
        let start = from + rel + "icg check --command \"".len();
        let end = start
            + readme[start..]
                .find('"')
                .unwrap_or_else(|| panic!("the example command should close its quote"));
        let command = &readme[start..end];
        assert!(
            DEMO_VERDICTS.iter().any(|(arg, _)| *arg == command),
            "README shows `icg check --command \"{command}\"` but no \
             documented verdict covers it -- add it to DEMO_VERDICTS (and to \
             demo.sh) so the claim is executed, not just printed"
        );
        from = end;
    }
}

/// The safe-pattern count the demo surfaces state in words, parsed from
/// "<word> safe patterns".
fn stated_safe_pattern_count(text: &str) -> usize {
    let words = [
        "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven",
        "twelve",
    ];
    for (index, word) in words.iter().enumerate() {
        if text.contains(&format!("{word} safe patterns")) {
            return index + 1;
        }
    }
    panic!(
        "the demo surfaces should state the openbao pack's safe-pattern \
         count as '<word> safe patterns'; none found"
    );
}

/// The ids rendered as safe patterns in the evaluation figure, read off its
/// `<text>safe-…</text>` elements.
fn figure_rendered_safe_ids(svg: &str) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    let mut from = 0usize;
    while let Some(rel) = svg[from..].find(">safe-") {
        let start = from + rel + 1;
        let end = start
            + svg[start..]
                .find('<')
                .unwrap_or_else(|| panic!("the safe-pattern text element should close"));
        ids.insert(svg[start..end].to_owned());
        from = end;
    }
    assert!(
        !ids.is_empty(),
        "the evaluation figure should render its safe patterns one id at a \
         time; the parser found none and has probably rotted"
    );
    ids
}

/// The evaluation figure's safe-pattern claims must hold against the
/// loaded openbao pack: the stated count, the ids it walks one at a time,
/// and the guarded-pattern narrative its verdict step renders.
#[test]
fn evaluation_figure_claims_match_the_openbao_pack() {
    let pack: serde_json::Value = serde_json::from_str(&repo_relative("packs/openbao.json"))
        .expect("openbao pack should be valid JSON");
    let safe: BTreeSet<String> = pack["safe_patterns"]
        .as_array()
        .expect("openbao pack should carry safe_patterns")
        .iter()
        .map(|pattern| {
            pattern["id"]
                .as_str()
                .expect("safe pattern should carry an id")
                .to_owned()
        })
        .collect();

    let svg = repo_relative("docs/assets/icg-evaluation.svg");
    let flat = flattened(&svg);

    // The stated count, on both surfaces that state it.
    assert_eq!(
        stated_safe_pattern_count(&flat),
        safe.len(),
        "icg-evaluation.svg states a safe-pattern count that disagrees with \
         packs/openbao.json -- the figure and the pack must move together"
    );
    assert_eq!(
        stated_safe_pattern_count(&flattened(&repo_relative("README.md"))),
        safe.len(),
        "README's evaluation alt text states a safe-pattern count that \
         disagrees with packs/openbao.json"
    );

    // Every id the figure renders must ship, and every shipped safe pattern
    // must be rendered: the figure walks the pack's list one id at a time,
    // so a rename leaves it describing a rule that does not exist and an
    // addition leaves the walkthrough incomplete.
    let rendered = figure_rendered_safe_ids(&svg);
    assert_eq!(
        rendered, safe,
        "icg-evaluation.svg's safe-pattern walkthrough disagrees with \
         packs/openbao.json's safe_patterns"
    );

    // The verdict step: README's alt text says "the second one matches and
    // its deny channel becomes the verdict". That names a pack ordering,
    // not just a rule -- keep openbao-destructive-verb second and denying.
    let guarded = pack["guarded_patterns"]
        .as_array()
        .expect("openbao pack should carry guarded_patterns");
    let second = guarded
        .get(1)
        .expect("the openbao pack should keep at least two guarded patterns");
    assert_eq!(
        second["id"], "openbao-destructive-verb",
        "README's alt text and the figure both say the *second* guarded \
         pattern produces the deny -- keep openbao-destructive-verb second, \
         or reword both surfaces together"
    );
    assert_eq!(
        second["redirect"]["channel"], "deny",
        "the verdict channel README's alt text claims for the matched rule"
    );
    assert!(
        flat.contains("openbao-destructive-verb") && svg.contains(">MATCH<"),
        "the figure should keep rendering the guarded match on \
         openbao-destructive-verb"
    );

    // The pinned repro command must stay a demo command these tests
    // execute, still carrying --debug.
    const REPRO_MARKER: &str = "Reproduce this trace: icg check --command \"";
    let Some((_, rest)) = flat.split_once(REPRO_MARKER) else {
        panic!(
            "icg-evaluation.svg should keep pinning its repro command as \
             'Reproduce this trace: icg check --command \"…\" --debug'"
        );
    };
    let command = rest
        .split('"')
        .next()
        .expect("the repro command should close its quote");
    assert!(
        DEMO_VERDICTS.iter().any(|(arg, _)| *arg == command),
        "the figure's repro command {command:?} is not one demo.sh runs -- \
         the walkthrough is about a command the front door executes"
    );
    assert!(
        rest[command.len()..].starts_with("\" --debug"),
        "the figure's repro command must carry --debug; the trace is the \
         thing being reproduced"
    );
}

/// The figure's pinned repro command, run for real, must produce the trace
/// the figure renders: every shipped safe pattern tried and none matching,
/// the guarded match on openbao-destructive-verb, the deny attributed to
/// pack=openbao / pattern=openbao-destructive-verb. (--debug writes the
/// trace to stderr; the decision stays on stdout.)
#[test]
fn evaluation_figure_repro_command_produces_the_rendered_trace() {
    let pack: serde_json::Value = serde_json::from_str(&repo_relative("packs/openbao.json"))
        .expect("openbao pack should be valid JSON");
    let safe: Vec<String> = pack["safe_patterns"]
        .as_array()
        .expect("openbao pack should carry safe_patterns")
        .iter()
        .map(|pattern| {
            pattern["id"]
                .as_str()
                .expect("safe pattern should carry an id")
                .to_owned()
        })
        .collect();

    let (stdout, stderr) = check_demo_command("bao kv destroy secret/app/db", &["--debug"]);
    for id in &safe {
        assert!(
            stderr.contains(&format!("{id}: NO MATCH")),
            "the figure claims every safe pattern is tried first and none \
             matches, but the --debug trace of its own repro command does \
             not show that for {id}:\n{stderr}"
        );
    }
    assert!(
        stderr.contains("openbao-destructive-verb: MATCH"),
        "the figure renders openbao-destructive-verb as the guarded match; \
         the trace must agree:\n{stderr}"
    );
    assert_eq!(
        verdict_of(&stdout),
        "DENIED",
        "the figure's repro command must produce the deny it renders:\n{stdout}"
    );
    for attribution in ["Pack: openbao", "Pattern: openbao-destructive-verb"] {
        assert!(
            stdout.contains(attribution),
            "the figure attributes the verdict to [pack=openbao, \
             pattern=openbao-destructive-verb]; the output must carry \
             {attribution:?}:\n{stdout}"
        );
    }
}

/// One pattern line of a `--debug` trace block: the pattern id and the
/// status the engine printed for it ("MATCH", "NO MATCH", "SKIPPED
/// (disabled)", "SKIPPED (verified override)").
struct TracePatternRow {
    id: String,
    status: String,
}

impl TracePatternRow {
    fn matched(&self) -> bool {
        self.status == "MATCH"
    }
}

/// One `Pack dispatched:` block of the trace: the input it was handed and
/// its safe/guarded pattern rows in trace order.
struct TracePackBlock {
    input: String,
    safe: Vec<TracePatternRow>,
    guarded: Vec<TracePatternRow>,
}

/// The parsed `--debug` trace: one block per dispatched pack and the
/// final-verdict line. The renderer walks a sorted set of packs, so block
/// order carries no meaning; every structural claim below is per pack.
struct DebugTrace {
    blocks: BTreeMap<String, TracePackBlock>,
    final_verdict: String,
}

/// The status half of one indented pattern line --
/// `  <id>: NO MATCH (check: command regex "…")` -- or `None` for the
/// section's `(none)` placeholder and anything else that is not a row.
fn trace_pattern_row(trimmed: &str) -> Option<TracePatternRow> {
    let (id, rest) = trimmed.split_once(": ")?;
    let status = rest
        .split(" (check:")
        .next()
        .unwrap_or(rest)
        .trim()
        .to_owned();
    Some(TracePatternRow {
        id: id.to_owned(),
        status,
    })
}

fn parse_debug_trace(trace: &str) -> DebugTrace {
    #[derive(PartialEq)]
    enum Section {
        Off,
        Safe,
        Guarded,
    }

    let mut blocks: BTreeMap<String, TracePackBlock> = BTreeMap::new();
    let mut final_verdict = String::new();
    let mut current: Option<(String, TracePackBlock)> = None;
    let mut section = Section::Off;

    let mut flush = |current: &mut Option<(String, TracePackBlock)>| {
        if let Some((id, block)) = current.take() {
            blocks.insert(id, block);
        }
    };

    for line in trace.lines() {
        if let Some(rest) = line.strip_prefix("Pack dispatched: ") {
            flush(&mut current);
            section = Section::Off;
            if rest == "none" {
                continue;
            }
            let (id, input) = rest
                .split_once(" (input: ")
                .unwrap_or_else(|| panic!("malformed dispatch line {line:?}"));
            current = Some((
                id.to_owned(),
                TracePackBlock {
                    input: input.trim_end_matches(')').to_owned(),
                    safe: Vec::new(),
                    guarded: Vec::new(),
                },
            ));
            continue;
        }
        if let Some(rest) = line.strip_prefix("Final verdict: ") {
            flush(&mut current);
            final_verdict = rest.to_owned();
            continue;
        }
        let Some((_, block)) = current.as_mut() else {
            continue;
        };
        match line.trim() {
            "Safe patterns checked:" => {
                section = Section::Safe;
                continue;
            }
            "Guarded patterns checked:" => {
                section = Section::Guarded;
                continue;
            }
            _ => {}
        }
        let Some(row) = trace_pattern_row(line.trim()) else {
            continue;
        };
        match section {
            Section::Safe => block.safe.push(row),
            Section::Guarded => block.guarded.push(row),
            Section::Off => {}
        }
    }
    flush(&mut current);

    assert!(
        !blocks.is_empty(),
        "the --debug trace yielded no dispatched pack blocks -- the parser \
         has probably rotted:\n{trace}"
    );
    assert!(
        !final_verdict.is_empty(),
        "the --debug trace carries no 'Final verdict:' line -- the parser \
         has probably rotted:\n{trace}"
    );
    DebugTrace {
        blocks,
        final_verdict,
    }
}

/// `tool_keywords` of every pack shipped under packs/, keyed by pack id --
/// the dispatch surface the figure's "dispatched to rule packs by tool
/// keyword" claim is about.
fn shipped_pack_keywords() -> BTreeMap<String, Vec<String>> {
    let dir = shipped_packs_dir();
    let mut entries: Vec<PathBuf> = fs::read_dir(&dir)
        .unwrap_or_else(|error| panic!("should list {}: {error}", dir.display()))
        .map(|entry| entry.expect("packs/ entry should read").path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
        .collect();
    entries.sort();

    let mut map = BTreeMap::new();
    for path in entries {
        let text = fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("should read {}: {error}", path.display()));
        let pack: serde_json::Value =
            serde_json::from_str(&text).unwrap_or_else(|error| panic!("{path:?}: {error}"));
        let id = pack["id"]
            .as_str()
            .unwrap_or_else(|| panic!("{path:?}: every shipped pack should carry an id"))
            .to_owned();
        let keywords = pack["tool_keywords"]
            .as_array()
            .map(|values| {
                values
                    .iter()
                    .filter_map(|value| value.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        map.insert(id, keywords);
    }
    assert!(
        !map.is_empty(),
        "packs/ should ship at least one pack -- the keyword surface the \
         figure's dispatch claim rests on"
    );
    map
}

/// The pack the figure's `<desc>` names as the sole claimant: "…dispatched
/// to rule packs by tool keyword; only the openbao pack claims it."
fn desc_stated_claimant(desc: &str) -> String {
    let flat = flattened(desc);
    let (_, rest) = flat.split_once("only the ").expect(
        "the figure's <desc> should keep stating that only one pack claims \
         the command",
    );
    let (claimant, _) = rest
        .split_once(" pack claims it")
        .expect("the <desc>'s claiming-pack sentence should keep its shape");
    claimant.to_owned()
}

/// (id, rendered outcome) for every pattern row the evaluation figure
/// renders whose id starts with `prefix` -- `safe-` for the safe walk,
/// `openbao-` for the guarded walk. A row is a `<text>` element whose whole
/// content is the id, immediately followed by the `<text>` carrying its
/// outcome ("no match", "MATCH", "not reached"); document order is the
/// visual walk order.
fn figure_pattern_rows(svg: &str, prefix: &str) -> Vec<(String, String)> {
    let needle = format!(">{prefix}");
    let mut rows = Vec::new();
    let mut from = 0usize;
    while let Some(rel) = svg[from..].find(&needle) {
        let id_start = from + rel + 1;
        let id_len = svg[id_start..]
            .find('<')
            .unwrap_or_else(|| panic!("the {prefix} row's id text element should close"));
        let id = svg[id_start..id_start + id_len].to_owned();
        let cursor = id_start + id_len;
        let open = cursor
            + svg[cursor..].find("<text").unwrap_or_else(|| {
                panic!("the {prefix} row {id} should be followed by its outcome text element")
            });
        let content_start = open
            + svg[open..]
                .find('>')
                .unwrap_or_else(|| panic!("the outcome text element should open"))
            + 1;
        let close = svg[content_start..]
            .find('<')
            .unwrap_or_else(|| panic!("the outcome text element should close"));
        let end = content_start + close;
        rows.push((id, svg[content_start..end].trim().to_owned()));
        from = end;
    }
    rows
}

/// The (pack, pattern) attribution the figure's verdict step renders:
/// `permissionDecision: "deny"  ·  [pack=openbao,
/// pattern=openbao-destructive-verb]`.
fn figure_verdict_attribution(svg: &str) -> (String, String) {
    let (_, rest) = svg.split_once("[pack=").expect(
        "the figure's verdict step should keep rendering a [pack=…] \
         attribution",
    );
    let (pack, rest) = rest
        .split_once(", pattern=")
        .expect("the attribution should carry the pattern half");
    let pattern = rest
        .split(']')
        .next()
        .expect("the attribution should close its bracket");
    (pack.to_owned(), pattern.to_owned())
}

/// The figure narrates a *structure*, not just a verdict: dispatched to
/// rule packs by tool keyword with one claiming pack; that pack's safe
/// patterns tried first, every one missing; the guarded walk missing first
/// and matching second on the rule whose deny channel becomes the verdict.
/// The pins above hold the individual claims (the verdict, every safe id
/// NO MATCH, the stdout attribution) and `guarded_patterns[1]` in the pack
/// JSON -- none of them holds the walk itself to the real trace, so a pack
/// edit that reorders guarded patterns or changes the safe-pattern count
/// could falsify the animation and its `<desc>` while every per-claim pin
/// stayed green (swapping pack positions 0 and 1, for one, leaves the
/// winner at index 1). This test reads each value the figure states and
/// holds it to the `--debug` trace of the figure's own repro command.
#[test]
fn evaluation_figure_narrated_structure_matches_the_debug_trace() {
    let svg = repo_relative("docs/assets/icg-evaluation.svg");
    let flat = flattened(&svg);

    // The values the figure states.
    let claimant = desc_stated_claimant(&svg_desc(&svg));
    let stated_count = stated_safe_pattern_count(&flat);
    let safe_walk = figure_pattern_rows(&svg, "safe-");
    let guarded_walk = figure_pattern_rows(&svg, "openbao-");
    let (verdict_pack, verdict_pattern) = figure_verdict_attribution(&svg);

    assert_eq!(
        claimant, verdict_pack,
        "the figure's <desc> and its verdict step disagree about which pack \
         decides the command"
    );
    let mut winners = guarded_walk
        .iter()
        .filter(|(_, outcome)| outcome == "MATCH")
        .map(|(id, _)| id.as_str());
    let winner = winners
        .next()
        .expect("the figure should render exactly one guarded MATCH row");
    assert!(
        winners.next().is_none(),
        "the figure renders more than one guarded MATCH row -- \
         first-match-wins means a single walkthrough can only have one"
    );
    assert_eq!(
        winner, verdict_pattern,
        "the figure's matched guarded row and its verdict attribution name \
         different rules"
    );

    // The repro command the figure pins (the test above holds it to be a
    // demo command carrying --debug; this one runs it).
    const REPRO_MARKER: &str = "Reproduce this trace: icg check --command \"";
    let Some((_, rest)) = flat.split_once(REPRO_MARKER) else {
        panic!(
            "icg-evaluation.svg should keep pinning its repro command as \
             'Reproduce this trace: icg check --command \"…\" --debug'"
        );
    };
    let command = rest
        .split('"')
        .next()
        .expect("the repro command should close its quote");

    // The real trace.
    let (stdout, stderr) = check_demo_command(command, &["--debug"]);
    let trace = parse_debug_trace(&stderr);
    let claimed = trace.blocks.get(&claimant).unwrap_or_else(|| {
        panic!(
            "the trace never dispatches {claimant}, the pack the figure \
                 names as the only claimant:\n{stderr}"
        )
    });
    assert_eq!(
        claimed.input, command,
        "the claiming pack should be dispatched with the figure's own repro \
         command, not a segmentation of it:\n{stderr}"
    );

    // 1. The claiming pack. Unconditional packs (no tool_keywords) are
    //    dispatched for every command and claim nothing; every keyword pack
    //    the trace dispatches for this command is a second claimant, and
    //    the figure says there is exactly one.
    let shipped = shipped_pack_keywords();
    for id in trace.blocks.keys() {
        let keywords = shipped.get(id).unwrap_or_else(|| {
            panic!(
                "the trace dispatches {id}, which no pack under packs/ \
                 ships:\n{stderr}"
            )
        });
        assert!(
            keywords.is_empty() || id == &claimant,
            "the trace dispatches {id} by tool keyword for the figure's \
             repro command, but the figure says only {claimant} claims it -- \
             a second claimant falsifies the walkthrough:\n{stderr}"
        );
    }
    let claimant_keywords = &shipped[&claimant];
    assert!(
        !claimant_keywords.is_empty(),
        "the figure names {claimant} as claiming the command by tool \
         keyword, but the shipped pack declares no tool_keywords"
    );
    let first_token = command.split_whitespace().next().unwrap_or_default();
    assert!(
        claimant_keywords
            .iter()
            .any(|keyword| first_token.starts_with(keyword.as_str())),
        "the figure's claimant {claimant} reaches the command by tool \
         keyword, but none of {claimant_keywords:?} matches the command's \
         first word {first_token:?}:\n{stderr}"
    );

    // 2. The safe-pattern walk: the trace must check exactly the rows the
    //    figure renders, in the rendered order, in the stated count, and
    //    none of them may match -- the desc says they are "tried first and
    //    none match".
    assert_eq!(
        claimed.safe.len(),
        stated_count,
        "the trace checks {} safe pattern(s) for {claimant}, but the figure \
         states {} -- the count moved without the walkthrough:\n{stderr}",
        claimed.safe.len(),
        stated_count
    );
    let rendered_safe_ids: Vec<&str> = safe_walk.iter().map(|(id, _)| id.as_str()).collect();
    let traced_safe_ids: Vec<&str> = claimed.safe.iter().map(|row| row.id.as_str()).collect();
    assert_eq!(
        rendered_safe_ids, traced_safe_ids,
        "the figure's safe-pattern walkthrough must match the trace's check \
         order exactly -- a reorder, rename or omission invalidates the \
         animation:\n{stderr}"
    );
    for row in &claimed.safe {
        assert!(
            !row.matched(),
            "the figure claims every safe pattern misses for its repro \
             command, but {} came back {}:\n{stderr}",
            row.id,
            row.status
        );
    }

    // 3. The guarded walk: the figure's rows must agree with the trace
    //    position by position -- the miss the figure renders first really
    //    is what the trace checks first and really misses, and a pattern
    //    the figure renders as never reached must not have matched ahead of
    //    the winner.
    for (position, (id, outcome)) in guarded_walk.iter().enumerate() {
        let traced = claimed.guarded.get(position).unwrap_or_else(|| {
            panic!(
                "the figure walks a guarded pattern the trace's {claimant} \
                 block never reaches (position {position}, {id}):\n{stderr}"
            )
        });
        assert_eq!(
            id, &traced.id,
            "the figure's guarded walkthrough disagrees with the trace at \
             position {position} -- a reorder or rename invalidates the \
             animation:\n{stderr}"
        );
        match outcome.as_str() {
            "no match" => assert!(
                !traced.matched(),
                "the figure renders {id} missing, but the trace shows \
                 {}:\n{stderr}",
                traced.status
            ),
            "MATCH" => {}
            "not reached" => assert!(
                !traced.matched(),
                "the figure renders {id} as never reached, but the trace \
                 matched it -- first-match-wins moved ahead of the \
                 walkthrough:\n{stderr}"
            ),
            other => panic!(
                "the figure renders outcome {other:?} for {id} -- extend \
                 this test to hold that outcome to the trace"
            ),
        }
    }
    let winner_position = guarded_walk
        .iter()
        .position(|(id, _)| id == winner)
        .expect("the winner row is part of the walked rows");
    assert_eq!(
        claimed.guarded.iter().position(TracePatternRow::matched),
        Some(winner_position),
        "first-match-wins: the figure's winner ({winner}) must be the first \
         guarded pattern the trace matches -- something earlier in the pack \
         now fires first:\n{stderr}"
    );

    // 4. The verdict: the trace's own summary line must be the deny the
    //    figure attributes to [pack=…, pattern=…].
    assert_eq!(
        trace.final_verdict,
        format!("DENY ({verdict_pack}/{verdict_pattern})"),
        "the trace's final verdict must be the deny the figure's verdict \
         step attributes -- the walkthrough ends in that verdict:\n{stderr}"
    );
    assert_eq!(
        verdict_of(&stdout),
        "DENIED",
        "the figure's verdict step renders a deny; stdout must agree with \
         the trace it narrates:\n{stdout}"
    );
}

// ---------------------------------------------------------------------------
// Citation rot: every path the docs cite must resolve.
//
// Every guard above holds a document's *claims* to reality; none resolved
// the paths the docs cite. The 2026-08-25 audit's doc-vs-reality assertions
// cover quick-start's coverage table, the operator pack/pattern citations
// and the install-vs-release paths, and `scripts/check-doc-assets` sweeps
// README.md's references alone (and never runs under rust-verify -- only
// its fixture tests do). Nothing resolved the rest of the citation surface:
// the ~46 relative links in docs/README.md's documentation map, the scripts
// the prose tells a reader to run (`scripts/bench-check-latency`,
// `vhs docs/assets/demo.tape`), the binary assets those references depend
// on, or the map's count claims ("Twelve worked scenarios"). A moved page,
// a renamed script or a deleted gif therefore shipped as a dead link with
// every gate green. The sweeps below resolve each citation class against
// the tree -- the way a markdown renderer would, from the citing file's own
// directory -- and fail on a missing or zero-byte target, so citation rot
// fails the build the way pack drift already does (bead
// `irrevers-33f1c145`).
// ---------------------------------------------------------------------------

/// Files whose path citations are historical record, not live pointers.
///
/// `notes/ideas-ledger.md` names proposals that were mostly killed and
/// `notes/archive/` preserves audits of trees that no longer exist -- the
/// same two the command-existence scans skip. `notes/
/// bead-store-health-superseded.md` is the incident record of a script
/// whose *deletion* is the note's subject: it cites
/// `scripts/bead-starvation-unified-repair.sh` precisely because the path
/// no longer exists. Every other document under docs/ plus README.md and
/// AGENTS.md is held to the live tree.
fn historical_record(relative: &str) -> bool {
    relative.contains("ideas-ledger")
        || relative.contains("notes/archive/")
        || relative.contains("bead-store-health-superseded")
}

/// (repo-relative path, text) for every document the citation sweeps hold
/// to the tree.
fn cited_surfaces() -> Vec<(String, String)> {
    let root = audited_checkout();
    let mut files: Vec<PathBuf> = markdown_files(&root.join("docs"))
        .into_iter()
        .chain([root.join("README.md"), root.join("AGENTS.md")])
        .collect();
    files.sort();
    files
        .into_iter()
        .filter_map(|path| {
            let relative = path
                .strip_prefix(&root)
                .unwrap_or(&path)
                .display()
                .to_string();
            if historical_record(&relative) {
                return None;
            }
            let text = fs::read_to_string(&path).ok()?;
            Some((relative, text))
        })
        .collect()
}

/// (line, target) for every local reference a document makes: inline links
/// and images (`[text](target)`, `![alt](target)`) and `<img src="...">` --
/// the two reference forms these docs use. Matched over the whole text, not
/// per line, so a link whose label wraps still parses; line numbers come
/// from the match offset. Reference-style definitions (`[a]: b`) and
/// percent-encoded targets do not occur in these docs; if either form
/// lands, the sweep-total guards below stop passing and the parser gets
/// extended, rather than a citation silently escaping the sweep.
fn local_references(text: &str) -> Vec<(usize, String)> {
    let mut line_starts = vec![0usize];
    for (at, byte) in text.bytes().enumerate() {
        if byte == b'\n' {
            line_starts.push(at + 1);
        }
    }
    let line_of = |offset: usize| line_starts.partition_point(|&start| start <= offset);

    let mut found = Vec::new();
    // `[label](target "title")` -- matched anywhere, so a wrapped label
    // still parses. The target ends at the first ')' or whitespace, which
    // is also where a following title begins.
    let mut from = 0usize;
    while let Some(rel) = text[from..].find("](") {
        let open = from + rel + 2;
        from = open;
        let Some(close) = text[open..].find(')') else {
            continue;
        };
        let raw = &text[open..open + close];
        let target = raw.split_whitespace().next().unwrap_or_default();
        if !target.is_empty() && !target.starts_with('"') && !target.starts_with('\'') {
            found.push((line_of(open), target.to_owned()));
        }
        from = open + close;
    }
    // `<img ... src="...">` -- the README embeds its three figures this way,
    // which the bracket form above cannot see.
    let lowered = text.to_ascii_lowercase();
    let mut scan = 0usize;
    while let Some(rel) = lowered[scan..].find("src=") {
        let at = scan + rel + "src=".len();
        scan = at;
        let Some(quote) = text[at..].chars().next() else {
            continue;
        };
        if quote != '"' && quote != '\'' {
            continue;
        }
        let Some(close) = text[at + 1..].find(quote) else {
            continue;
        };
        found.push((line_of(at), text[at + 1..at + 1 + close].to_owned()));
        scan = at + 1 + close;
    }
    found
}

/// Off-repository targets are someone else's availability problem, and a
/// `#fragment` alone points at the citing document itself.
fn is_local_reference(target: &str) -> bool {
    if target.starts_with('#') || target.starts_with("//") {
        return false;
    }
    match target.find(':') {
        None => true,
        Some(at) => {
            let scheme = &target[..at];
            let scheme_shaped = scheme
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic())
                && scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'));
            !scheme_shaped
        }
    }
}

/// (line, token) for every `<prefix><path>` citation in `text` -- prose or
/// fenced, both are things a reader may type. The token run stops at the
/// first character that cannot appear in a repo path, trailing sentence
/// punctuation and directory slashes are trimmed, and a run embedded in a
/// longer path (`xscripts/`, `a/scripts/`) is not a citation of the prefix.
fn path_tokens(text: &str, prefix: &str) -> Vec<(usize, String)> {
    let mut found = Vec::new();
    for (number, line) in text.lines().enumerate() {
        let bytes = line.as_bytes();
        let mut from = 0usize;
        while let Some(rel) = line[from..].find(prefix) {
            let at = from + rel;
            from = at + prefix.len();
            if at > 0
                && (bytes[at - 1].is_ascii_alphanumeric()
                    || matches!(bytes[at - 1], b'_' | b'/' | b'-'))
            {
                continue;
            }
            let run: usize = line[at + prefix.len()..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '-'))
                .map(char::len_utf8)
                .sum();
            let token = line[at..at + prefix.len() + run]
                .trim_end_matches(['.', ',', ';', ':', '!', '/'])
                .to_owned();
            if !token.is_empty() {
                found.push((number + 1, token));
            }
        }
    }
    found
}

/// A target that exists must also carry what its extension declares -- the
/// same signatures scripts/check-doc-assets checks. A zero-byte gif or a
/// text file named .gif renders as a broken image, not as a working one.
fn asset_matches_declared_type(path: &Path, bytes: &[u8]) -> bool {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("gif") => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        Some("svg") => bytes[..bytes.len().min(1024)]
            .to_ascii_lowercase()
            .windows(b"<svg".len())
            .any(|window| window == b"<svg"),
        Some("sh") => bytes.starts_with(b"#!"),
        _ => true,
    }
}

/// Every relative reference in the live doc set must resolve to an existing,
/// non-empty target, resolved from the citing file's own directory the way
/// a markdown renderer resolves it.
///
/// docs/README.md's documentation map is the entry point the audit built the
/// repo around -- if one of its ~46 links dies, a newcomer's first click is
/// the thing that breaks, and nothing else in the tree would notice.
#[test]
fn docs_relative_references_resolve_to_existing_nonempty_targets() {
    let root = audited_checkout();
    let mut checked = 0usize;
    let mut map_links = 0usize;
    let mut offenders: Vec<String> = Vec::new();

    for (relative, text) in cited_surfaces() {
        let base = root
            .join(&relative)
            .parent()
            .expect("a doc path always has a parent")
            .to_path_buf();
        for (line, target) in local_references(&text) {
            if !is_local_reference(&target) {
                continue;
            }
            // A bare fragment ("#section") is same-document and was skipped
            // above; anything else keeps its path half.
            let Some(path) = target.split('#').next().filter(|part| !part.is_empty()) else {
                continue;
            };
            checked += 1;
            if relative == "docs/README.md" {
                map_links += 1;
            }
            let resolved = base.join(path);
            if !resolved.exists() {
                offenders.push(format!("{relative}:{line}: {target} -- missing"));
            } else if resolved.is_file()
                && fs::metadata(&resolved).map(|meta| meta.len()).unwrap_or(0) == 0
            {
                offenders.push(format!("{relative}:{line}: {target} -- zero bytes"));
            }
        }
    }

    assert!(
        map_links >= 30,
        "docs/README.md's documentation map should carry ~46 relative links, \
         the parser found {map_links} -- the extraction has probably rotted"
    );
    assert!(
        checked >= 150,
        "the live docs should carry ~290 relative references, swept \
         {checked} -- the parser has probably rotted into matching nothing"
    );
    assert!(
        offenders.is_empty(),
        "{} doc citation(s) do not resolve:\n  {}",
        offenders.len(),
        offenders.join("\n  ")
    );
}

/// Every `scripts/<path>` the live docs cite must exist in this tree and be
/// non-empty.
///
/// The prose cites scripts in runnable positions -- "run
/// `scripts/bench-check-latency`", "regenerate it with
/// `vhs docs/assets/demo.tape`" -- so a renamed or deleted script leaves a
/// documented procedure broken on every host at once. Nine distinct paths
/// are cited today; the sweep must keep seeing them.
#[test]
fn cited_script_paths_exist_in_the_tree() {
    let root = audited_checkout();
    let mut cited: BTreeSet<String> = BTreeSet::new();
    let mut offenders: Vec<String> = Vec::new();

    for (relative, text) in cited_surfaces() {
        for (line, token) in path_tokens(&text, "scripts/") {
            cited.insert(token.clone());
            let resolved = root.join(&token);
            if !resolved.exists() {
                offenders.push(format!("{relative}:{line}: {token} -- missing"));
            } else if resolved.is_file()
                && fs::metadata(&resolved).map(|meta| meta.len()).unwrap_or(0) == 0
            {
                offenders.push(format!("{relative}:{line}: {token} -- zero bytes"));
            }
        }
    }

    assert!(
        cited.len() >= 6,
        "the live docs should cite ~9 distinct scripts/ paths, found \
         {cited:?} -- the token extractor has probably rotted"
    );
    assert!(
        offenders.is_empty(),
        "{} cited script path(s) do not resolve:\n  {}",
        offenders.len(),
        offenders.join("\n  ")
    );
}

/// Every `docs/assets/<file>` the docs cite (and every bare `assets/<file>`
/// a doc cites from inside docs/) must exist, be non-empty, and match the
/// type its extension declares.
///
/// These are the binary surfaces the prose leans on -- the demo gif, the
/// two figures, the demo script and its tape -- and they fail differently
/// from text: a truncated upload or a failed regeneration leaves a file
/// that exists but is not the thing its name promises, which is exactly how
/// the previous demo gif went stale (irrevers-8c3bab0e).
#[test]
fn cited_asset_paths_exist_and_match_their_declared_type() {
    let root = audited_checkout();
    let mut cited: BTreeSet<String> = BTreeSet::new();
    let mut offenders: Vec<String> = Vec::new();

    for (relative, text) in cited_surfaces() {
        // `docs/assets/...` is repo-relative from any citing file; a bare
        // `assets/...` resolves from the citing file's own directory, as a
        // renderer would resolve it.
        let mut tokens = path_tokens(&text, "docs/assets/");
        if relative.starts_with("docs/") {
            tokens.extend(path_tokens(&text, "assets/"));
        }
        for (line, token) in tokens {
            let resolved = if token.starts_with("docs/assets/") || !relative.starts_with("docs/") {
                root.join(&token)
            } else {
                root.join(&relative).parent().unwrap().join(&token)
            };
            cited.insert(token.clone());
            let where_ = format!("{relative}:{line}: {token}");
            if !resolved.exists() {
                offenders.push(format!("{where_} -- missing"));
                continue;
            }
            // A directory citation (the docs index links `assets/` itself)
            // only owes existence.
            if !resolved.is_file() {
                continue;
            }
            let Ok(bytes) = fs::read(&resolved) else {
                offenders.push(format!("{where_} -- unreadable"));
                continue;
            };
            if bytes.is_empty() {
                offenders.push(format!("{where_} -- zero bytes"));
            } else if !asset_matches_declared_type(&resolved, &bytes) {
                offenders.push(format!(
                    "{where_} -- the extension declares a type the content is \
                     not (a failed regeneration or a truncated write?)"
                ));
            }
        }
    }

    assert!(
        cited.len() >= 4,
        "the live docs should cite ~5 distinct docs/assets files (demo.gif, \
         the two figures, demo.sh, demo.tape), found {cited:?} -- the token \
         extractor has probably rotted"
    );
    assert!(
        offenders.is_empty(),
        "{} cited asset path(s) are missing, empty, or the wrong type:\n  {}",
        offenders.len(),
        offenders.join("\n  ")
    );
}

/// The README's hero gif is regenerated by vhs from docs/assets/demo.tape,
/// whose `Output` directive names the file the recording writes. Pin the
/// triangle: the tape's Output must be exactly the gif the README embeds,
/// that file must be a real GIF, and the tape must still name demo.sh as
/// the source of the commands it plays. A renamed gif or a retargeted tape
/// otherwise ships a dead hero image with every gate green -- the failure
/// shape irrevers-8c3bab0e recorded for the previous generation.
#[test]
fn demo_tape_outputs_the_hero_image_the_readme_embeds() {
    let tape = repo_relative("docs/assets/demo.tape");
    let output = tape
        .lines()
        .find_map(|line| line.strip_prefix("Output "))
        .expect("demo.tape should carry a vhs `Output` directive naming the gif it writes")
        .trim();

    let readme = repo_relative("README.md");
    assert!(
        readme.contains(&format!("src=\"{output}\"")),
        "README should embed the gif the tape regenerates ({output:?}); the \
         hero image and the recording's Output directive have drifted apart"
    );

    let gif = audited_checkout().join(output);
    let bytes =
        fs::read(&gif).unwrap_or_else(|error| panic!("should read {}: {error}", gif.display()));
    assert!(
        bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        "{output} is the README's hero image and must be a real GIF; these \
         bytes are not (a failed or partial vhs run?)"
    );
    assert!(
        tape.contains("demo.sh"),
        "demo.tape's header should keep naming demo.sh as the source of the \
         commands the recording plays"
    );
}

/// docs/README.md's map describes examples/README.md as "Twelve worked
/// scenarios"; nothing held that count to the page. The `### Scenario N:`
/// headings are the ground truth: they must number contiguously from 1,
/// and the map's claim must quote their count in words.
#[test]
fn examples_scenario_count_matches_the_documented_claim() {
    let examples = repo_relative("docs/examples/README.md");
    let mut numbers: Vec<u32> = Vec::new();
    for line in examples.lines() {
        let Some(rest) = line.strip_prefix("### Scenario ") else {
            continue;
        };
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        let number: u32 = digits
            .parse()
            .unwrap_or_else(|_| panic!("scenario heading {line:?} should carry a number"));
        numbers.push(number);
    }
    assert!(
        numbers.len() >= 10,
        "examples/README.md should carry ~12 worked scenarios, found {} -- \
         the heading extraction has probably rotted",
        numbers.len()
    );
    numbers.sort_unstable();
    numbers.dedup();
    for (index, number) in numbers.iter().enumerate() {
        assert_eq!(
            *number,
            index as u32 + 1,
            "examples/README.md's scenario headings should number contiguously \
             from 1; a gap means a scenario was added or removed without the \
             count claims moving"
        );
    }

    let map = repo_relative("docs/README.md");
    let claim = format!("{} worked scenarios", count_word(numbers.len()));
    assert!(
        map.contains(&claim),
        "docs/README.md's map should describe examples/README.md as \
         {claim:?} -- the claim disagrees with the page's scenario headings"
    );
}

/// Every decision record under docs/adr/ must be indexed in the
/// documentation map.
///
/// The map opens with "Everything under `docs/` in one place", but a
/// decision record was not a thing it indexed: ADR-001 shipped 2026-09-19
/// and the map grew no adr/ section for it, so the one document recording
/// *why* the kubectl pack looks the way it does was reachable only by
/// already knowing to look -- every other route to it (quick-start, the
/// migration guide, the parity gate, both indexes) linked the record while
/// the entry point linking to *them* did not. Enumerating docs/adr/ keeps
/// the next accepted record from going unindexed the same way; link
/// resolution itself is held by
/// `docs_relative_references_resolve_to_existing_nonempty_targets`.
#[test]
fn documentation_map_indexes_every_adr_record() {
    let adr_dir = audited_checkout().join("docs/adr");
    let mut records: Vec<String> = fs::read_dir(&adr_dir)
        .unwrap_or_else(|error| panic!("should list {}: {error}", adr_dir.display()))
        .map(|entry| entry.expect("adr directory entry").path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("md"))
        .map(|path| {
            path.file_name()
                .expect("adr file name")
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    records.sort();
    assert!(
        !records.is_empty(),
        "docs/adr/ should hold the accepted decision records; if the \
         directory moved, move this guard with it"
    );

    let map = repo_relative("docs/README.md");
    for record in &records {
        assert!(
            map.contains(&format!("](adr/{record})")),
            "docs/README.md's map does not index docs/adr/{record} -- the map \
             opens by claiming to cover everything under docs/, so a decision \
             record outside it is invisible exactly the way ADR-001 was for \
             the week after it shipped"
        );

        // The map indexes *accepted* decisions; the record must still say so.
        let text = repo_relative(&format!("docs/adr/{record}"));
        let status = text
            .lines()
            .find(|line| line.starts_with("**Status:**"))
            .unwrap_or_else(|| panic!("docs/adr/{record} should carry a **Status:** line"));
        assert!(
            status.contains("Accepted"),
            "docs/adr/{record} is indexed as an accepted decision but its \
             status line reads {status:?}; index it as what it is"
        );
    }

    // The two index pages that route a reader to the kubectl decision must
    // keep their links: the operator index's design-references list, and the
    // developer guide where it explains why no kubectl wrapper symlink
    // exists.
    let operators = repo_relative("docs/operators/README.md");
    assert!(
        operators.contains("](../adr/001-kubectl-mutation-pack.md)"),
        "docs/operators/README.md should keep linking the kubectl decision \
         record from its design references"
    );
    let developers = repo_relative("docs/developers/README.md");
    assert!(
        developers.contains("](../adr/001-kubectl-mutation-pack.md)"),
        "docs/developers/README.md should keep linking the kubectl decision \
         where it explains why no kubectl wrapper symlink exists"
    );
}
