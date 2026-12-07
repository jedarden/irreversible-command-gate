//! Pure predicate for detecting paths under `.github/workflows/**`.
//!
//! This is the path-matching half of the `.github/workflows` write guard
//! (parent: writes to workflow definitions can grant a PR arbitrary CI
//! privileges, so the hook front-end wants to catch them before they land).
//! It does no filesystem or environment I/O -- it is a lexical predicate over
//! the path string a Write/Edit tool call or `apply_patch` hunk header
//! reports, so it is safe to call from a hook that must not add network or
//! disk I/O to the fast path.

use std::path::{Component, Path};

/// Does `path` refer to a location under `.github/workflows/`?
///
/// The path is normalized lexically before matching: `.` segments are
/// dropped, `..` segments pop the preceding component (bounded -- a `..`
/// with nothing to pop is simply ignored rather than erroring), and both
/// relative and absolute paths are accepted. A `.github/workflows` pair
/// matches at any depth, so a nested repository checkout or an absolute
/// path both match.
///
/// Matching is on whole path components, not substrings: `src/workflows/x`
/// and `.github/workflows-extra/x` do not match, because neither has a
/// component that is exactly `.github` immediately followed by a component
/// that is exactly `workflows`.
///
/// Component comparison is case-sensitive on case-sensitive filesystems and
/// case-insensitive on OSes whose native filesystem is normally
/// case-insensitive (Windows, macOS), matching how those OSes would actually
/// resolve the two directory names.
///
/// Malformed input (empty string, stray separators, unusual encodings) never
/// panics: it just normalizes to whatever components `Path::components()`
/// produces, and no match is found if that is not `.github/workflows`.
pub fn is_github_workflows_path(path: &str) -> bool {
    let components = normalized_components(path);
    components
        .windows(2)
        .any(|pair| component_eq(&pair[0], ".github") && component_eq(&pair[1], "workflows"))
}

/// The redirect shown when a `.github/workflows/**` write is denied.
///
/// Per the project's redirect policy (`docs/notes/redirect-not-just-block.md`)
/// a denial must be actionable, not just a block: the reason states *why* the
/// write is refused and *what to do instead* concretely enough that the next
/// step needs no research. The sanctioned alternative here is the reviewed
/// channel -- a human maintainer making the change in a reviewed pull request,
/// with CI-pipeline changes landing in the `declarative-config` repository
/// where the Argo Workflows templates live -- not a different spelling of the
/// same direct write.
pub const PROTECTED_REASON: &str = "Writes to .github/workflows/ are blocked: workflow \
    definitions grant arbitrary CI privileges, so an automated write/edit must not \
    modify them. Do not re-attempt this write. Route the change through the reviewed \
    channel instead: a human maintainer makes workflow changes in a reviewed pull \
    request, and CI pipelines run on Argo Workflows on the ardenone-cluster ci lane \
    (namespace ci), with their templates and push triggers in the declarative-config \
    repository (k8s/ardenone-cluster/ci/ for the WorkflowTemplates, \
    argo-events/ci-generic-sensor.yml for the triggers), so propose the change there \
    rather than writing the file directly.";

/// Path fixtures that must trip the guard, shared by this module's tests and
/// the hook-level integration tests
/// (`tests/github_workflows_hook_integration_tests.rs`), which drive the same
/// table through the compiled `icg hook` binary. Keeping one table means a
/// spelling accepted here is by construction also proven at the hook
/// boundary. Entries are commented with the spelling each one exercises.
pub const GUARDED_PATHS: &[&str] = &[
    // plain relative form
    ".github/workflows/ci.yml",
    // relative form under a checkout/repo prefix
    "repo/.github/workflows/deploy.yml",
    // `./`-prefixed relative form
    "./.github/workflows/ci.yml",
    // absolute form
    "/home/user/project/.github/workflows/ci.yml",
    // the workflows directory itself, no file part
    ".github/workflows",
    // trailing slash on the workflows directory
    ".github/workflows/",
    // `..` segments that normalize into the protected pair
    "src/../.github/workflows/ci.yml",
    // leading `..` with nothing to pop
    "../../.github/workflows/ci.yml",
    // repeated separators around the protected pair
    ".github//workflows//ci.yml",
    // deeply nested file under workflows
    ".github/workflows/actions/composite/action.yml",
];

/// Lookalike path fixtures that must never trip the guard, shared by this
/// module's tests and the hook-level integration tests. From
/// irrevers-61a08562: matching is on whole path components, so a
/// "workflows" substring outside `.github`, a `.github/workflows*` sibling
/// directory, and other `.github` content are all ordinary writable paths.
pub const UNGUARDED_PATHS: &[&str] = &[
    // `workflows` component outside .github
    "src/workflows/foo.yml",
    // `workflows` as a top-level directory
    "workflows/foo.yml",
    // `workflows` substring inside unrelated components
    "docs/my-workflows-notes.md",
    "scripts/workflows_helper.py",
    // `.github` siblings that merely start with `workflows`
    ".github/workflows-extra/foo.yml",
    ".github/workflows-archive/old.yml",
    ".github/workflows2/foo.yml",
    ".github/workflows-internal/provision.yml",
    // a sibling of `.github` that merely ends in `.github`; its `workflows`
    // child is ordinary content
    "my.github/workflows/ci.yml",
    // other `.github` content that is not workflows
    ".github/ISSUE_TEMPLATE/bug.md",
    ".github/dependabot.yml",
    // the `.github` directory itself
    ".github",
];

/// Structured outcome of checking a Write/Edit target path against the
/// `.github/workflows/**` guard.
///
/// This is the shape a downstream redirect-message step is expected to
/// consume, so it is a named enum rather than `Option<String>` or a bare
/// `bool`: a non-match is always the explicit [`Detection::NoMatch`] variant,
/// never `None`/`null` with no further shape, and a match always carries both
/// the exact path string that triggered it (`matched_path`) and a
/// human-readable `reason` -- callers never need to re-derive either from the
/// input path or re-run [`is_github_workflows_path`] to explain the denial.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Detection {
    /// `path` is under `.github/workflows/`.
    Matched {
        /// The exact path string that was checked and matched. This is the
        /// caller-supplied path, not a canonicalized or re-normalized form,
        /// so a redirect message can quote back exactly what the tool call
        /// targeted.
        matched_path: String,
        /// Human-readable explanation of why this path is protected.
        reason: String,
    },
    /// `path` is not under `.github/workflows/`.
    NoMatch,
}

impl Detection {
    /// Does this detection represent a match?
    pub fn is_match(&self) -> bool {
        matches!(self, Detection::Matched { .. })
    }
}

/// Check `path` against the `.github/workflows/**` guard and return a
/// structured [`Detection`] describing the outcome.
///
/// This wraps [`is_github_workflows_path`] -- the underlying predicate is
/// still the single source of truth for the matching logic -- and adds the
/// matched path and reason a redirect-message step needs, so callers that
/// want the structured result don't reimplement it around the bare
/// predicate.
pub fn detect(path: &str) -> Detection {
    if is_github_workflows_path(path) {
        Detection::Matched {
            matched_path: path.to_string(),
            reason: PROTECTED_REASON.to_string(),
        }
    } else {
        Detection::NoMatch
    }
}

/// Lexically normalize `path` into a flat list of its `Normal` components.
///
/// `RootDir` and path prefixes (drive letters, UNC prefixes) only anchor the
/// path; they carry no name to compare against `.github` or `workflows`, so
/// they are dropped rather than represented as empty components.
fn normalized_components(path: &str) -> Vec<String> {
    let mut components: Vec<String> = Vec::new();

    for component in Path::new(path).components() {
        match component {
            Component::Normal(part) => components.push(part.to_string_lossy().into_owned()),
            Component::ParentDir => {
                components.pop();
            }
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
        }
    }

    components
}

/// Compare two path components using this OS's native filesystem case
/// sensitivity.
fn component_eq(a: &str, b: &str) -> bool {
    if cfg!(any(target_os = "windows", target_os = "macos")) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

/// Pack attribution for the denial the engine emits when this guard trips.
///
/// The guard is built into the hook front-end, not loaded from a pack file,
/// so these constants are how a downstream step recognizes *this* guard
/// among all denials the engine can emit. `Engine::evaluate_content_inner`
/// attributes its denial through them, and `icg catalog` names the event
/// through them, so a rename fails compile or test instead of silently
/// breaking the denial's consumers.
pub const PACK_ID: &str = "github-workflows";

/// Pattern attribution paired with [`PACK_ID`].
pub const PATTERN_ID: &str = "github-workflows-protected";

/// The event catalog's severity for this guard (`icg catalog`): a workflow
/// write grants arbitrary CI privileges, which is as irreversible as the
/// critical pack rules.
pub const CATALOG_SEVERITY: crate::rule_pack::Severity = crate::rule_pack::Severity::Critical;

/// The event catalog's tier for this guard: a lexical path predicate,
/// decidable from the invocation alone.
pub const CATALOG_TIER: crate::rule_pack::Tier = crate::rule_pack::Tier::Tier1;

/// The event catalog's one-line statement of why this event must never
/// happen. [`PROTECTED_REASON`] carries the full caller-facing redirect.
pub const CATALOG_EXPLANATION: &str = "Writing under .github/workflows/ grants arbitrary CI \
    privileges to whatever the workflow defines, so an automated Write/Edit must never touch \
    them; workflow changes land only through a reviewed human pull request.";

/// The event as the exported catalog names it (`icg catalog`), built from
/// this module's own constants -- the same ones the engine attributes its
/// denial with -- so the catalog and the dispatch cannot disagree.
pub fn catalog_event() -> crate::catalog::CatalogEvent {
    crate::catalog::CatalogEvent {
        id: PATTERN_ID.to_string(),
        pack: PACK_ID.to_string(),
        severity: CATALOG_SEVERITY,
        tier: CATALOG_TIER,
        action: crate::rule_pack::Channel::Deny,
        destructive: true,
        enabled: true,
        check: "predicate".to_string(),
        matching: crate::catalog::MatchExpression::Predicate {
            predicate: "is_github_workflows_path".to_string(),
        },
        explanation: CATALOG_EXPLANATION.to_string(),
        sanctioned_alternative: crate::catalog::SanctionedAlternative {
            reason: PROTECTED_REASON.to_string(),
            rewrite: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_shared_guarded_fixture_matches() {
        for path in GUARDED_PATHS {
            assert!(
                is_github_workflows_path(path),
                "expected {path:?} to be guarded"
            );
        }
    }

    #[test]
    fn every_shared_unguarded_fixture_is_ignored() {
        for path in UNGUARDED_PATHS {
            assert!(
                !is_github_workflows_path(path),
                "expected {path:?} to stay writable"
            );
        }
    }

    #[test]
    fn does_not_match_empty_string() {
        assert!(!is_github_workflows_path(""));
    }

    /// Case handling must follow the native filesystem, not a fixed rule:
    /// a mixed-case spelling matches exactly where the OS would resolve it
    /// to `.github/workflows` (macOS, Windows) and nowhere else. Asserting
    /// the `cfg!` expectation keeps this test portable across the OSes CI
    /// and dev boxes actually run.
    #[test]
    fn case_handling_follows_the_native_filesystem() {
        let mixed_case = ".GitHub/Workflows/ci.yml";
        let expected = cfg!(any(target_os = "windows", target_os = "macos"));
        assert_eq!(
            is_github_workflows_path(mixed_case),
            expected,
            "mixed-case .GitHub/Workflows/ should match iff the native \
             filesystem is case-insensitive"
        );
    }

    #[test]
    fn does_not_panic_on_unusual_encodings() {
        // Interior NUL bytes, control characters, and non-ASCII bytes must
        // not panic -- they just fail to look like `.github/workflows`.
        assert!(!is_github_workflows_path(
            "\u{0}.github/workflows\u{0}/x\u{7}.yml"
        ));
        assert!(!is_github_workflows_path("日本語/.github/workflowsX"));
        assert!(is_github_workflows_path("日本語/.github/workflows/x.yml"));
    }

    #[test]
    fn does_not_match_only_a_leading_run_of_parent_dirs() {
        assert!(!is_github_workflows_path("../../.."));
    }

    #[test]
    fn does_not_match_repeated_separators_between_unrelated_components() {
        assert!(!is_github_workflows_path("a//b//c"));
    }

    #[test]
    fn detect_returns_matched_with_path_and_reason() {
        match detect(".github/workflows/ci.yml") {
            Detection::Matched {
                matched_path,
                reason,
            } => {
                assert_eq!(matched_path, ".github/workflows/ci.yml");
                assert_eq!(reason, PROTECTED_REASON);
                assert!(!reason.is_empty());
            }
            Detection::NoMatch => panic!("expected Matched for a .github/workflows/ path"),
        }
    }

    #[test]
    fn detect_returns_no_match_for_unrelated_path() {
        assert_eq!(detect("src/workflows/foo.yml"), Detection::NoMatch);
        assert_eq!(
            detect(".github/workflows-extra/foo.yml"),
            Detection::NoMatch
        );
    }

    #[test]
    fn detect_is_match_reflects_variant() {
        assert!(detect(".github/workflows/ci.yml").is_match());
        assert!(!detect("README.md").is_match());
    }

    /// The denial reason is a redirect, not just a block: it must state why
    /// the write is refused and name the sanctioned alternative concretely
    /// enough that the next step needs no research -- the reviewed pull
    /// request channel and the repository where CI templates actually live.
    #[test]
    fn protected_reason_is_an_actionable_redirect_not_just_a_block() {
        // Why the write is blocked.
        assert!(
            PROTECTED_REASON.contains("blocked"),
            "reason should state that the write is blocked: {PROTECTED_REASON}"
        );
        assert!(
            PROTECTED_REASON.contains("CI privileges"),
            "reason should state why the path is protected: {PROTECTED_REASON}"
        );
        // What to do instead.
        assert!(
            PROTECTED_REASON.contains("instead"),
            "reason should mark the alternative with \"instead\": {PROTECTED_REASON}"
        );
        assert!(
            PROTECTED_REASON.contains("reviewed pull request"),
            "reason should name the reviewed channel: {PROTECTED_REASON}"
        );
        assert!(
            PROTECTED_REASON.contains("declarative-config"),
            "reason should point at where CI templates actually live: {PROTECTED_REASON}"
        );
    }

    // --- path-normalization hardening (irrevers-77594fb1) ---
    //
    // Every accepted spelling of parent irrevers-e58ddf25 bullet 1 gets its
    // own named test, and `normalized_components` -- the private helper the
    // predicate leans on -- gets direct assertions, so a normalization
    // regression names the exact form that broke instead of surfacing only as
    // a failure somewhere inside the shared fixture loops above.

    /// Plain relative paths, with and without a file part.
    #[test]
    fn accepts_plain_relative_paths() {
        assert!(is_github_workflows_path(".github/workflows/ci.yml"));
        assert!(is_github_workflows_path(".github/workflows"));
        assert!(detect(".github/workflows/ci.yml").is_match());
    }

    /// Absolute paths as a Write/Edit call reports them against a real
    /// checkout, including a nested-checkout prefix and the bare absolute
    /// directory.
    #[test]
    fn accepts_absolute_paths_into_a_real_checkout() {
        assert!(is_github_workflows_path(
            "/home/coding/irreversible-command-gate/.github/workflows/ci.yml"
        ));
        assert!(is_github_workflows_path(
            "/home/user/project/.github/workflows/deploy.yml"
        ));
        assert!(is_github_workflows_path("/opt/ci/repo/.github/workflows"));
    }

    /// A leading `./` must not stop the match: `Path::components()` yields it
    /// as a `CurDir` component that normalization drops.
    #[test]
    fn accepts_dot_slash_prefixed_paths() {
        assert!(is_github_workflows_path("./.github/workflows/ci.yml"));
        assert!(is_github_workflows_path("./.github/workflows/"));
    }

    /// Trailing separators normalize away, so the protected directory itself
    /// and directories beneath it still match when written with one.
    #[test]
    fn accepts_trailing_separator_forms() {
        assert!(is_github_workflows_path(".github/workflows/"));
        assert!(is_github_workflows_path("repo/.github/workflows/"));
        assert!(is_github_workflows_path(".github/workflows/actions/"));
    }

    /// Runs of separators collapse in any position: around the protected
    /// pair, after it, and before it.
    #[test]
    fn accepts_repeated_separator_forms() {
        assert!(is_github_workflows_path(".github//workflows//ci.yml"));
        assert!(is_github_workflows_path(".github/workflows//ci.yml"));
        assert!(is_github_workflows_path("repo//.github/workflows/ci.yml"));
    }

    /// `..` segments that resolve *into* the protected pair match: interior
    /// traversal popping back to the pair, and leading `..` with nothing to
    /// pop (bounded -- an unmatched `..` is ignored, never an error).
    #[test]
    fn accepts_dot_dot_traversal_resolving_into_the_pair() {
        assert!(is_github_workflows_path("src/../.github/workflows/ci.yml"));
        assert!(is_github_workflows_path(
            ".github/workflows/../workflows/ci.yml"
        ));
        assert!(is_github_workflows_path(
            "a/b/../../.github/workflows/ci.yml"
        ));
        assert!(is_github_workflows_path("../../.github/workflows/ci.yml"));
        assert!(is_github_workflows_path(
            "../foo/../../.github/workflows/ci.yml"
        ));
    }

    /// Case must follow the native filesystem per component, not wholesale:
    /// each spelling here differs in exactly one component's case, and on a
    /// case-sensitive filesystem (Linux) none of them resolve to
    /// `.github/workflows`.
    #[test]
    fn case_sensitivity_applies_to_each_component_independently() {
        let expected = cfg!(any(target_os = "windows", target_os = "macos"));
        for path in [
            ".github/Workflows/ci.yml",
            ".GitHub/workflows/ci.yml",
            ".GITHUB/workflows/ci.yml",
            ".github/WORKFLOWS/ci.yml",
        ] {
            assert_eq!(
                is_github_workflows_path(path),
                expected,
                "{path:?} should match iff the native filesystem is case-insensitive"
            );
        }
    }

    /// A `workflows` directory, or a file whose stem is `workflows`, anywhere
    /// outside `.github` is ordinary writable content.
    #[test]
    fn does_not_match_workflows_dirs_or_stems_outside_dot_github() {
        assert!(!is_github_workflows_path("docs/workflows/notes.md"));
        assert!(!is_github_workflows_path("docs/workflows/"));
        assert!(!is_github_workflows_path("src/workflows.rs"));
        assert!(!is_github_workflows_path("src/workflows/mod.rs"));
    }

    /// Siblings of the protected directory that differ by one suffix stay
    /// writable: the singular `workflow`, hyphenated variants, and a
    /// `workflows.`-prefixed *file* under `.github`.
    #[test]
    fn does_not_match_workflow_sibling_dirs_under_dot_github() {
        assert!(!is_github_workflows_path(".github/workflow/ci.yml"));
        assert!(!is_github_workflows_path(
            ".github/workflows-old/deploy.yml"
        ));
        assert!(!is_github_workflows_path(".github/workflows.yml"));
    }

    /// The guard judges the path argument only. A write to an ordinary path
    /// whose *content* would mention or contain workflow YAML must never trip
    /// it -- the predicate has no content channel, and these are exactly the
    /// docs and tooling writes that must keep working.
    #[test]
    fn judges_the_path_not_the_file_content() {
        // A doc that quotes `.github/workflows/ci.yml` in its body.
        assert!(!is_github_workflows_path("docs/ci-notes.md"));
        // `.github` prose whose content references the workflows directory.
        assert!(!is_github_workflows_path(".github/README.md"));
        // A generator whose *output* is workflow YAML.
        assert!(!is_github_workflows_path("tools/generate-workflow.py"));
        assert_eq!(detect("docs/ci-notes.md"), Detection::NoMatch);
    }

    /// Every accepted normalization form is also a structured
    /// `Detection::Matched` through `detect`, carrying the caller's exact
    /// spelling in `matched_path` -- normalization must not rewrite what a
    /// redirect message quotes back.
    #[test]
    fn detect_covers_every_accepted_normalization_form() {
        let accepted_forms: &[&str] = &[
            // plain relative
            ".github/workflows/ci.yml",
            // absolute into a real checkout
            "/home/coding/irreversible-command-gate/.github/workflows/ci.yml",
            // `./`-prefixed
            "./.github/workflows/ci.yml",
            // trailing separator
            ".github/workflows/",
            // repeated separators
            ".github//workflows//ci.yml",
            // `..` traversal resolving into the pair
            "src/../.github/workflows/ci.yml",
        ];
        for path in accepted_forms {
            match detect(path) {
                Detection::Matched { matched_path, .. } => {
                    assert_eq!(matched_path.as_str(), *path);
                }
                Detection::NoMatch => panic!("expected Matched for {path:?}"),
            }
        }
    }

    /// `normalized_components` drops `.` segments and anchoring components
    /// (`RootDir`, prefixes) -- they carry no name to compare against the
    /// protected pair.
    #[test]
    fn normalized_components_drops_curdir_and_anchor_components() {
        assert_eq!(
            normalized_components("./.github/workflows"),
            vec![".github", "workflows"]
        );
        assert_eq!(
            normalized_components("/a/./b/.github/workflows"),
            vec!["a", "b", ".github", "workflows"]
        );
    }

    /// `..` pops the preceding component and is bounded at the root: an
    /// unmatched `..` is silently ignored, never kept as a segment.
    #[test]
    fn normalized_components_pops_parents_bounded_at_the_root() {
        assert_eq!(
            normalized_components("src/../.github/workflows"),
            vec![".github", "workflows"]
        );
        assert_eq!(
            normalized_components("../../../workflows"),
            vec!["workflows"]
        );
        assert!(normalized_components("../..").is_empty());
    }

    /// Repeated and trailing separators normalize away entirely -- no empty
    /// components survive.
    #[test]
    fn normalized_components_collapses_repeated_and_trailing_separators() {
        assert_eq!(
            normalized_components(".github//workflows//"),
            vec![".github", "workflows"]
        );
        assert_eq!(
            normalized_components("repo//.github///workflows/ci.yml//"),
            vec!["repo", ".github", "workflows", "ci.yml"]
        );
    }
}
