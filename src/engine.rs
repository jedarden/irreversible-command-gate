//! Engine: command-mode and content-mode input acquisition and pack dispatch
//!
//! This module handles:
//! - Input acquisition from PreToolUse JSON (hook mode) or argv (wrapper mode)
//! - Command-mode: shell line segmentation (splits on ;/&&/||/, skips sudo/env-assignment/wrapper prefixes)
//!   Basename-matching tokens against tool_keywords for pack dispatch
//! - Pack dispatch: routes tokens to matching packs and evaluates guarded_patterns
//! - Content-mode: file path + content reading from Write/Edit or normalized
//!   Codex apply_patch PreToolUse JSON (storage-class, image-tag packs)

use crate::fail_closed::{PolicyStore, LEGACY_FAIL_CLOSED_ENV};
use crate::rule_pack::Pack;
use crate::telemetry::CheckResultToVerdict;
use crate::value_derivation::render_reason;
use anyhow::{Context, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Component, Path, PathBuf};

/// PreToolUse hook JSON structure for Claude Code/Codex.
///
/// Claude Code and Codex use snake_case on the hook wire, while the original
/// ICG parser accepted the camelCase spelling used by its early fixtures.
/// Keep both spellings as aliases so one adapter can serve either harness and
/// old callers remain source-compatible.
///
/// This represents the input format from the PreToolUse hook system,
/// which provides tool invocation context for validation before execution.
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreToolUseInput {
    /// The name of the tool being invoked (e.g., "Bash", "Write", "Edit", "apply_patch")
    #[serde(rename = "toolName", alias = "tool_name")]
    pub tool_name: String,

    /// The input parameters for the tool
    #[serde(rename = "toolInput", alias = "tool_input")]
    pub tool_input: ToolInput,

    /// Optional unique identifier for this tool invocation
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "id", alias = "toolUseId", alias = "tool_use_id")]
    pub id: Option<String>,

    /// Optional timestamp of the tool invocation
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,

    /// Optional session identifier
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(alias = "session_id")]
    pub session_id: Option<String>,
}

/// Tool input parameters vary by tool type
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolInput {
    /// Bash command string (for Bash tool)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,

    /// File path for Write/Edit operations
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "filePath", alias = "file_path")]
    pub file_path: Option<String>,

    /// Full file content (for Write tool)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,

    /// Old string being replaced (for Edit tool)
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "oldString", alias = "old_string")]
    pub old_string: Option<String>,

    /// New string to replace with (for Edit tool)
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "newString", alias = "new_string")]
    pub new_string: Option<String>,

    /// Encoding for file operations (e.g., "base64")
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encoding: Option<String>,

    /// MIME type for file operations
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "mimeType", alias = "mime_type")]
    pub mime_type: Option<String>,
}

/// Validation error for PreToolUse input
#[derive(Debug, thiserror::Error)]
pub enum PreToolUseError {
    #[error("Invalid JSON format: {0}")]
    InvalidJson(String),

    #[error("Missing required field: {0}")]
    MissingField(String),

    #[error("Invalid tool name: {0}")]
    InvalidToolName(String),

    #[error("Invalid tool input for {tool}: {reason}")]
    InvalidInput { tool: String, reason: String },

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}

/// Result type for PreToolUse parsing
pub type PreToolUseResult<T> = std::result::Result<T, PreToolUseError>;

/// Command input source
#[derive(Debug, Clone, PartialEq)]
pub enum CommandSource {
    /// From PreToolUse JSON stdin (hook mode)
    Hook(String),
    /// From wrapped-command argv (PATH-wrapper mode)
    Argv(Vec<String>),
}

/// Content input source (for Write/Edit or normalized apply_patch operations)
#[derive(Debug, Clone, PartialEq)]
pub enum ContentSource {
    /// Write operation: full file content
    Write { file_path: String, content: String },
    /// Edit operation: old and new content
    Edit {
        file_path: String,
        old_content: String,
        new_content: String,
    },
}

impl ContentSource {
    /// Get the file path being written/edited
    pub fn file_path(&self) -> &str {
        match self {
            ContentSource::Write { file_path, .. } => file_path,
            ContentSource::Edit { file_path, .. } => file_path,
        }
    }

    /// Get all content that should be checked (for Write, this is the full content;
    /// for Edit, this is both old and new content to catch introductions in new_content)
    pub fn content_to_check(&self) -> Vec<&str> {
        match self {
            ContentSource::Write { content, .. } => vec![content],
            ContentSource::Edit {
                old_content,
                new_content,
                ..
            } => {
                vec![old_content, new_content]
            }
        }
    }

    /// Get just the new content (the actual change being made)
    pub fn new_content(&self) -> &str {
        match self {
            ContentSource::Write { content, .. } => content,
            ContentSource::Edit { new_content, .. } => new_content,
        }
    }

    /// Check if this content applies to a specific file glob
    pub fn matches_glob(&self, glob: &str) -> bool {
        path_matches_glob(self.file_path(), glob)
    }
}

/// Normalize the file edits carried by a Codex `apply_patch` command into the
/// content-mode shape used by the rest of the engine.
///
/// Codex sends the patch text in `tool_input.command`, rather than sending a
/// Claude Code-style `filePath` and `content`. Content rules only need the
/// target path and the text that the patch adds (plus context lines), so a
/// patch can be checked without applying it or mutating the workspace. A
/// single patch may contain multiple file headers; callers should evaluate
/// every returned source.
///
/// Parsing is defensive and never panics. Every header form that touches a
/// file (`*** Add File:`, `*** Update File:`, `*** Delete File:`, and
/// `*** Move to:`, whose source path is kept as its own entry) contributes a
/// source, so a patch that touches a guarded path anywhere among many files
/// is checked on that file. A truncated patch -- `*** Begin Patch` present,
/// `*** End Patch` lost to a cut-off generation -- is salvaged as far as it
/// parsed; only input with no Begin marker at all, or with no file header,
/// is rejected as [`PreToolUseError::InvalidInput`], which callers treat as
/// unmatched and route to their fail-open handling.
pub fn normalize_apply_patch(command: &str) -> PreToolUseResult<Vec<ContentSource>> {
    let mut saw_begin = false;
    let mut files = Vec::new();
    let mut current: Option<(String, String)> = None;

    for raw_line in command.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let trimmed = line.trim();

        if trimmed == "*** Begin Patch" {
            if saw_begin {
                return Err(PreToolUseError::InvalidInput {
                    tool: "apply_patch".to_string(),
                    reason: "patch contains more than one begin marker".to_string(),
                });
            }
            saw_begin = true;
            continue;
        }

        if trimmed == "*** End Patch" {
            flush_patch_file(&mut current, &mut files);
            break;
        }

        if !saw_begin {
            // Some wrappers include a shell preamble before the canonical
            // marker. Ignore it, but still require an actual patch below.
            continue;
        }

        if let Some(path) = line.strip_prefix("*** Update File: ") {
            flush_patch_file(&mut current, &mut files);
            current = Some((path.trim().to_string(), String::new()));
            continue;
        }

        if let Some(path) = line.strip_prefix("*** Add File: ") {
            flush_patch_file(&mut current, &mut files);
            current = Some((path.trim().to_string(), String::new()));
            continue;
        }

        if let Some(path) = line.strip_prefix("*** Delete File: ") {
            flush_patch_file(&mut current, &mut files);
            current = Some((path.trim().to_string(), String::new()));
            continue;
        }

        // A move header follows an update header. The destination is the
        // file that Codex will write, so use it for applies_to dispatch.
        // The source path is still touched too -- after the move it no
        // longer exists -- so it is flushed as its own entry and checked
        // like any other header, rather than being overwritten here and
        // letting a move out of a guarded directory escape the guard.
        if let Some(path) = line.strip_prefix("*** Move to: ") {
            let destination = path.trim().to_string();
            if let Some((current_path, content)) = current.take() {
                if current_path == destination {
                    current = Some((current_path, content));
                } else {
                    files.push((current_path, content));
                    current = Some((destination, String::new()));
                }
            }
            continue;
        }

        // Hunk and patch metadata are not file content. In particular, do
        // not treat a git-style +++ header as an added line.
        if trimmed.starts_with("@@")
            || line.starts_with("--- ")
            || line.starts_with("+++ ")
            || line.starts_with("*** ")
        {
            continue;
        }

        if let Some((_, content)) = current.as_mut() {
            if let Some(added) = line.strip_prefix('+') {
                content.push_str(added);
                content.push('\n');
            } else if let Some(context) = line.strip_prefix(' ') {
                content.push_str(context);
                content.push('\n');
            }
            // Removed lines are deliberately omitted. They are not part of
            // the content that will exist after the patch is applied.
        }
    }

    // Malformed input is parsed defensively: a patch with no `*** Begin
    // Patch` marker at all is not patch text, so it stays InvalidInput and
    // the caller's fail-open handling applies. A *truncated* patch (Begin
    // seen, End lost to a cut-off generation or stream) is salvageable --
    // every file header already seen names a file the patch was about to
    // touch, so those entries are returned and checked like any complete
    // patch rather than discarded into the fail-open path. The final flush
    // is what salvages the header still open when the End marker never
    // arrives; for a complete patch it is a no-op (End already flushed).
    flush_patch_file(&mut current, &mut files);

    if !saw_begin {
        return Err(PreToolUseError::InvalidInput {
            tool: "apply_patch".to_string(),
            reason: "patch must contain *** Begin Patch and *** End Patch".to_string(),
        });
    }

    if files.is_empty() {
        return Err(PreToolUseError::InvalidInput {
            tool: "apply_patch".to_string(),
            reason: "patch does not contain a file header".to_string(),
        });
    }

    Ok(files
        .into_iter()
        .map(|(file_path, content)| ContentSource::Write { file_path, content })
        .collect())
}

/// Convenience form for callers that know an `apply_patch` contains exactly
/// one file.
pub fn normalize_single_apply_patch(command: &str) -> PreToolUseResult<ContentSource> {
    let mut sources = normalize_apply_patch(command)?;
    if sources.len() != 1 {
        return Err(PreToolUseError::InvalidInput {
            tool: "apply_patch".to_string(),
            reason: "patch contains more than one file".to_string(),
        });
    }
    Ok(sources.remove(0))
}

fn flush_patch_file(current: &mut Option<(String, String)>, files: &mut Vec<(String, String)>) {
    if let Some(file) = current.take() {
        files.push(file);
    }
}

/// Match a write target against a file-path glob from a pack's `applies_to` list.
///
/// Globs without a path separator (for example, `*.yaml`) are matched against
/// the target's basename. Globs with a separator are matched against the full
/// path and each path suffix, so a relative selector such as `.beads/**` also
/// works when the hook reports an absolute path. `*` matches within one path
/// component; `**` may also cross path separators.
fn path_matches_glob(path: &str, glob: &str) -> bool {
    let path = normalize_path(path);
    let mut glob = normalize_path(glob);

    if glob.is_empty() {
        return false;
    }

    // A trailing slash denotes a directory and everything below it. This is
    // useful for the beads selector whether it is written as `.beads/` or the
    // more explicit `.beads/**`.
    if glob.ends_with('/') {
        glob.push_str("**");
    }

    let has_separator = glob.contains('/');
    if !has_separator {
        let basename = path.rsplit('/').next().unwrap_or(path.as_str());
        return wildcard_match(basename, &glob);
    }

    path_candidates(&path)
        .iter()
        .any(|candidate| wildcard_match(candidate, &glob))
}

fn normalize_path(value: &str) -> String {
    value
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_string()
}

/// Return the full path and relative suffixes for matching relative selectors
/// against absolute hook paths.
fn path_candidates(path: &str) -> Vec<String> {
    let mut candidates = Vec::new();
    let without_leading_slash = path.trim_start_matches('/');

    candidates.push(path.to_string());
    if without_leading_slash != path {
        candidates.push(without_leading_slash.to_string());
    }

    for (index, character) in without_leading_slash.char_indices() {
        if character == '/' && index + 1 < without_leading_slash.len() {
            candidates.push(without_leading_slash[index + 1..].to_string());
        }
    }

    candidates
}

/// Match a glob against one normalized path. This deliberately stays local to
/// the engine so pack dispatch does not need filesystem I/O or another runtime
/// dependency.
fn wildcard_match(value: &str, pattern: &str) -> bool {
    let value: Vec<char> = value.chars().collect();
    let pattern: Vec<char> = pattern.chars().collect();
    let mut memo = vec![vec![None; value.len() + 1]; pattern.len() + 1];

    fn visit(
        value: &[char],
        pattern: &[char],
        value_index: usize,
        pattern_index: usize,
        memo: &mut [Vec<Option<bool>>],
    ) -> bool {
        if let Some(result) = memo[pattern_index][value_index] {
            return result;
        }

        let result = if pattern_index == pattern.len() {
            value_index == value.len()
        } else if pattern[pattern_index] == '*' {
            let is_double_star =
                pattern_index + 1 < pattern.len() && pattern[pattern_index + 1] == '*';

            if is_double_star {
                // `**/` may consume zero directories, or any number of path
                // characters before the next slash.
                let after_stars = pattern_index + 2;
                let skip_double_star = if after_stars < pattern.len() && pattern[after_stars] == '/'
                {
                    visit(value, pattern, value_index, after_stars + 1, memo)
                } else {
                    visit(value, pattern, value_index, after_stars, memo)
                };
                skip_double_star
                    || (value_index < value.len()
                        && visit(value, pattern, value_index + 1, pattern_index, memo))
            } else {
                // A single star is confined to one path component.
                visit(value, pattern, value_index, pattern_index + 1, memo)
                    || (value_index < value.len()
                        && value[value_index] != '/'
                        && visit(value, pattern, value_index + 1, pattern_index, memo))
            }
        } else if value_index < value.len()
            && (pattern[pattern_index] == '?' || pattern[pattern_index] == value[value_index])
        {
            visit(value, pattern, value_index + 1, pattern_index + 1, memo)
        } else {
            false
        };

        memo[pattern_index][value_index] = Some(result);
        result
    }

    visit(&value, &pattern, 0, 0, &mut memo)
}

/// Return an absolute, lexically normalized path for a hook-reported target.
///
/// The target may not exist yet (a Write commonly creates a new file), so this
/// intentionally does not use `canonicalize`. Lexical normalization is enough
/// to keep `..` components from changing which repository root is inspected.
fn absolute_normalized_path(path: &Path) -> Option<PathBuf> {
    let mut normalized = if path.is_absolute() {
        PathBuf::new()
    } else {
        std::env::current_dir().ok()?
    };

    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(Path::new("/")),
            Component::CurDir => {}
            Component::ParentDir => {
                // Do not allow a relative path to escape the current directory
                // while it is being normalized. Absolute paths are already
                // anchored at the filesystem root.
                let _ = normalized.pop();
            }
            Component::Normal(component) => normalized.push(component),
        }
    }

    Some(normalized)
}

/// Check the beads protection predicate for a Write/Edit target.
///
/// The target must be under the repository root's `.beads/` directory, and
/// that repository root must have `.git` as a directory. A `.git` file
/// identifies a linked worktree and is deliberately allowed because it is not
/// the shared primary checkout.
/// Directories under `.beads/` that hold tool output or agent scratch rather
/// than the store. Writing here cannot corrupt a concurrent worker's view.
///
/// `state/` and `logs/` are an agent convention, not a bead-rs one -- bead-rs
/// creates beads.db, checkpoint/, config.json, diagnostics/, receipts/ and
/// traces/. They are gitignored and carry no tracked files.
const BEADS_NON_STORE_DIRS: [&str; 7] = [
    "state",
    "logs",
    "diagnostics",
    "traces",
    "receipts",
    "crash-reports",
    "backup",
];

/// Is this path part of the shared bead STORE -- the data whose concurrent
/// mutation corrupts other workers?
///
/// Not simply "anything under .beads/". That was the original test, and on
/// lab it denied 23 writes in 21 hours, every one a scratch script such as
/// `.beads/state/<bead-id>/render_markdown.py`. The rule is Critical and its
/// message tells the caller to make a git worktree; neither is right for a
/// throwaway file in a gitignored directory.
///
/// A linked worktree (`.git` is a file) is never guarded: it is the escape
/// hatch the rule's own redirect recommends.
fn is_shared_beads_target(file_path: &str) -> bool {
    let Some(path) = absolute_normalized_path(Path::new(file_path)) else {
        return false;
    };

    let mut ancestor = Some(path.as_path());
    while let Some(candidate) = ancestor {
        let git_path = candidate.join(".git");
        if git_path.is_dir() || git_path.is_file() {
            if !git_path.is_dir() {
                return false;
            }
            let beads_root = candidate.join(".beads");
            let Ok(relative) = path.strip_prefix(&beads_root) else {
                return false;
            };
            return is_bead_store_path(relative);
        }
        ancestor = candidate.parent();
    }

    false
}

/// Classify a path relative to `.beads/`.
fn is_bead_store_path(relative: &Path) -> bool {
    let mut components = relative.components();
    let Some(first) = components.next() else {
        return false; // `.beads` itself
    };
    let first = first.as_os_str().to_string_lossy();

    // A recognised non-store subdirectory, at any depth beneath it.
    if BEADS_NON_STORE_DIRS
        .iter()
        .any(|dir| first == *dir || first.starts_with(&format!("{dir}-")))
    {
        return false;
    }

    // The durable checkpoint is store state.
    if first == "checkpoint" {
        return true;
    }

    // Otherwise only top-level store files count. A file nested under an
    // unrecognised subdirectory is somebody's working directory, not the
    // store, and defaulting it to "guarded" is what produced the 23 false
    // positives.
    if components.next().is_some() {
        return false;
    }
    matches!(
        first.as_ref(),
        "beads.db"
            | "beads.db-shm"
            | "beads.db-wal"
            | "beads.db.lock"
            | "config.json"
            | "config.yaml"
            | "events.jsonl"
            | "heartbeats.jsonl"
            | "issues.jsonl"
    )
}

/// Input source from PreToolUse hook
#[derive(Debug, Clone, PartialEq)]
pub enum InputSource {
    /// Bash command (for command-mode packs: vault, git, secrets, misc, tmux)
    Command(CommandSource),
    /// File content (for content-mode packs: storage-class, image-tag)
    Content(ContentSource),
    /// Multiple file contents normalized from one Codex `apply_patch` call.
    ContentBatch(Vec<ContentSource>),
}

/// Normalized command token ready for pack matching
#[derive(Debug, Clone, PartialEq)]
pub struct CommandToken {
    /// The basename-matched executable (e.g., "vault", "git", not "/usr/bin/vault")
    pub executable: String,
    /// Remaining arguments after segmentation and prefix-stripping
    pub args: Vec<String>,
}

/// Check result from evaluating a command against a rule pack
#[derive(Debug, Clone, PartialEq)]
pub enum CheckResult {
    /// Command is allowed (no patterns matched or only safe_patterns matched)
    Allowed,
    /// Command is denied with a reason
    Denied {
        reason: String,
        pack_id: String,
        pattern_id: String,
        /// The exact path string a Write/Edit targeted when the denial comes
        /// from a path guard, carried verbatim from the detection that
        /// produced it (currently only the `.github/workflows` guard). It is
        /// the caller-supplied path, not a canonicalized form, so a redirect
        /// message can quote back exactly what the tool call aimed at.
        /// `None` for command-mode denials and for content-pattern denials
        /// that are not path-scoped -- those deny on command text or file
        /// content, so there is no single path to attribute.
        matched_path: Option<String>,
    },
    /// Command should be rewritten (updatedInput channel)
    Rewrite {
        reason: String,
        rewrite: String,
        pack_id: String,
        pattern_id: String,
    },
    /// Command allowed but with warning (additionalContext channel)
    Warning {
        reason: String,
        pack_id: String,
        pattern_id: String,
    },
}

/// One lexing context: top-level shell text, or the interior of a `$( )`
/// command substitution.
///
/// Each context carries its own quote, escape, heredoc, and word state, so a
/// quote or heredoc opened inside a substitution can neither swallow text
/// that belongs outside it nor leak its own state outward. That isolation is
/// what the double-quoted commit-message corpus shape needs: the first `"` in
/// the heredoc body used to close the outer word and fragment the message
/// into three argv words the anchored pack regexes cannot match.
#[derive(Clone, Default)]
struct LexContext {
    /// Quote character currently open in this context, if any.
    quote: Option<char>,
    /// The previous character was a backslash outside quotes.
    escaped: bool,
    /// Words accumulated for the command being lexed in this context.
    command: Vec<String>,
    /// The word currently being accumulated.
    word: String,
    /// Whether `word` holds content (or an open quote) worth emitting.
    word_started: bool,
    /// Heredocs pending on this line: delimiter, tab stripping, expansion.
    /// Only command substitutions in expanding bodies are inspected.
    pending_heredocs: Vec<(String, bool, bool)>,
    /// Whether an argument used quoting (digits in quotes are not an IO number).
    word_quoted: bool,
    /// Descriptor destinations: true means contained, false means transcript-visible.
    output_fds: HashMap<u32, bool>,
    /// Preserve redirection text for existing noncredential regex consumers.
    redirect_words: Vec<String>,
    captured_stdout: bool,
    inherited_assignment_word: bool,
    /// Unquoted `(` grouping depth. A `)` closes the substitution only when
    /// this is zero, so the paren that ends `$( (rm -rf /) )` closes the
    /// subshell grouping, not the substitution.
    grouping_depth: usize,
}

fn finish_word_ctx(ctx: &mut LexContext) {
    if ctx.word_started {
        ctx.command.push(std::mem::take(&mut ctx.word));
        ctx.word_started = false;
        ctx.word_quoted = false;
    }
}

fn finish_command_ctx(commands: &mut Vec<(Vec<String>, bool)>, ctx: &mut LexContext) {
    finish_word_ctx(ctx);
    if !ctx.command.is_empty() {
        ctx.command.append(&mut ctx.redirect_words);
        // Preserve the known general assignment lexer boundary, but attribute
        // direct credential captures so an explicit 1>&2 cannot leak unnoticed.
        if ctx.inherited_assignment_word
            && ctx.command.get(1).map(String::as_str) == Some("credential")
            && ctx.command.get(2).map(String::as_str) == Some("fill")
        {
            if let Some((name, executable)) = ctx.command[0].split_once('=') {
                if is_env_assignment_prefix(&format!("{name}="))
                    && executable_basename(executable) == "git"
                {
                    ctx.command[0] = executable.to_string();
                }
            }
        }
        let contained = ctx
            .output_fds
            .get(&1)
            .copied()
            .unwrap_or(ctx.captured_stdout);
        commands.push((std::mem::take(&mut ctx.command), contained));
    }
    // A redirection-only command changes its own descriptors, not those of
    // the command after a separator.
    ctx.output_fds.clear();
    ctx.redirect_words.clear();
    ctx.inherited_assignment_word = false;
}

/// Open a command-substitution context on `$(`.
///
/// The outer context is pushed verbatim and restored by `close_substitution`;
/// what the interior inherits is decided here. A substitution that *captures*
/// into an env assignment (`TOKEN=$(git ...)`) keeps the assignment target as
/// a prefix of its first word, so the token dispatches exactly as the glued
/// `TOKEN=$(git` word always did -- which is what keeps the git pack's
/// captured-credential-fill allowance working. Any other interior word starts
/// clean, because a substitution mid-word still *runs* its commands: the
/// shell executes `rm` in `a$(rm -rf /)` even though the output concatenates.
fn open_substitution(
    stack: &mut Vec<LexContext>,
    outer: &LexContext,
    allow_assignment: bool,
) -> LexContext {
    stack.push(outer.clone());
    let inherits_assignment = allow_assignment && is_env_assignment_prefix(&outer.word);
    LexContext {
        word: if inherits_assignment {
            outer.word.clone()
        } else {
            String::new()
        },
        word_started: inherits_assignment,
        captured_stdout: inherits_assignment
            && outer.command.iter().all(|word| {
                word.split_once('=')
                    .is_some_and(|(name, _)| is_env_assignment_prefix(&format!("{name}=")))
            }),
        inherited_assignment_word: inherits_assignment,
        ..Default::default()
    }
}

/// Close the innermost command-substitution context on an unquoted `)`.
fn close_substitution(
    commands: &mut Vec<(Vec<String>, bool)>,
    stack: &mut Vec<LexContext>,
    ctx: &mut LexContext,
) {
    finish_command_ctx(commands, ctx);
    if let Some(mut outer) = stack.pop() {
        // A heredoc declared inside the substitution but not yet terminated
        // keeps its place in line: its body starts on the next line however
        // the nesting unwinds, and the next newline consumes it.
        let mut inner_heredocs = std::mem::take(&mut ctx.pending_heredocs);
        outer.pending_heredocs.append(&mut inner_heredocs);
        *ctx = outer;
    }
}

/// Is this word text an env assignment awaiting its value, e.g. `TOKEN=`
/// immediately before a `$(`? Mirrors the engine's env_assign_pattern so a
/// captured substitution is recognized without recompiling a regex per word.
fn is_env_assignment_prefix(word: &str) -> bool {
    let Some(name) = word.strip_suffix('=') else {
        return false;
    };
    !name.is_empty()
        && name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Consume `$(( ... ))` arithmetic expansion as literal word characters.
///
/// The interior is an expression, not commands, so it must not open a nested
/// context -- and its closing parens must not be mistaken for the end of one
/// (in `$(echo $((1+2)))` the first `)` belongs to the arithmetic). The scan
/// tracks bracket depth so nested expressions such as `$(( (a+b)*c ))` stay
/// inside the word. A quote or shell metacharacter is not arithmetic-shaped;
/// bailing out there resumes ordinary lexing, which is both today's behavior
/// and the conservative reading of malformed input -- it can never swallow a
/// command separator.
fn consume_arithmetic(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    word: &mut String,
    word_started: &mut bool,
) {
    *word_started = true;
    word.push('$');
    let mut depth = 0usize;
    while let Some(character) = chars.next() {
        word.push(character);
        match character {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return;
                }
            }
            // A backslash escapes the next character even here; keep both so
            // an escaped separator cannot split a command mid-expansion.
            '\\' => {
                if let Some(next) = chars.next() {
                    word.push(next);
                }
            }
            '\n' | ';' | '&' | '|' | '\'' | '"' | '`' => return,
            _ => {}
        }
    }
}

/// Split shell input into command-word vectors without invoking a shell.
///
/// This is intentionally a small lexer rather than a shell evaluator. The
/// guard needs to identify command boundaries and argv words, but must not
/// execute expansions or run anything supplied by the caller. Quotes and
/// backslash escapes are removed so rule expressions see the words that the
/// shell would pass to the executable.
///
/// A top-level `$( )` -- or one inside a double-quoted word, where the shell
/// still runs it -- opens a nested command context: its interior is lexed as
/// commands with its own quote and heredoc state, and the matching `)` pops
/// back to the surrounding word. Commands the shell would run must reach
/// pack dispatch whether they are written directly or inside a substitution;
/// before nesting existed, every command inside `$( )` was invisible.
fn lex_shell_commands(input: &str) -> Vec<Vec<String>> {
    lex_shell_commands_with_output(input)
        .into_iter()
        .map(|(words, _)| words)
        .collect()
}

fn lex_shell_commands_with_output(input: &str) -> Vec<(Vec<String>, bool)> {
    lex_shell_context(input, false)
}

fn lex_shell_context(input: &str, heredoc: bool) -> Vec<(Vec<String>, bool)> {
    let mut commands = Vec::new();
    // Contexts surrounding the one being lexed, outermost first. Empty when
    // the current context is the top level.
    let mut stack: Vec<LexContext> = Vec::new();
    let mut ctx = LexContext {
        quote: heredoc.then_some('"'),
        ..Default::default()
    };

    let mut chars = input.chars().peekable();
    while let Some(character) = chars.next() {
        if ctx.escaped {
            // A backslash-newline is a shell line continuation. For all other
            // characters, retain the escaped character as part of this word.
            if character != '\n' {
                ctx.word.push(character);
                ctx.word_started = true;
            }
            ctx.escaped = false;
            continue;
        }

        if let Some(active_quote) = ctx.quote {
            if character == active_quote && !(heredoc && stack.is_empty()) {
                ctx.quote = None;
                ctx.word_started = true;
            } else if active_quote == '"' && character == '\\' {
                // Inside double quotes only shell-special escapes lose their
                // backslash. Keep other backslashes literal.
                match chars.peek().copied() {
                    Some(next @ ('"' | '\\' | '$' | '`' | '\n')) => {
                        chars.next();
                        if next != '\n' {
                            ctx.word.push(next);
                            ctx.word_started = true;
                        }
                    }
                    _ => {
                        ctx.word.push(character);
                        ctx.word_started = true;
                    }
                }
            } else if active_quote == '"' && character == '$' && chars.peek() == Some(&'(') {
                // A command substitution inside double quotes is still run by
                // the shell. Nesting is what keeps the surrounding word intact
                // while the interior lexes as commands. Consume the paren so
                // the nested context cannot mistake it for a grouping `(`.
                chars.next();
                let allow_assignment = !(heredoc && stack.is_empty());
                ctx = open_substitution(&mut stack, &ctx, allow_assignment);
            } else {
                ctx.word.push(character);
                ctx.word_started = true;
            }
            continue;
        }

        match character {
            '$' if chars.peek() == Some(&'(') => {
                let mut lookahead = chars.clone();
                lookahead.next();
                if lookahead.next() == Some('(') {
                    consume_arithmetic(&mut chars, &mut ctx.word, &mut ctx.word_started);
                } else {
                    // Consume the paren with the `$`: leaving it for the next
                    // iteration would open the nested context and then count
                    // this same paren as a grouping `(` inside it, so the
                    // substitution's closing `)` would never pop.
                    chars.next();
                    ctx = open_substitution(&mut stack, &ctx, true);
                }
            }
            // Consume heredoc prose separately from ordinary command syntax;
            // its quotes cannot swallow commands after the terminator.
            '<' if chars.peek() == Some(&'<') => {
                chars.next();
                if chars.peek() == Some(&'<') {
                    // `<<<` is a herestring: its operand is an ordinary word
                    // on the same line, with no body to consume.
                    chars.next();
                    finish_word_ctx(&mut ctx);
                    continue;
                }
                let strip_tabs = if chars.peek() == Some(&'-') {
                    chars.next();
                    true
                } else {
                    false
                };
                while matches!(chars.peek(), Some(' ' | '\t')) {
                    chars.next();
                }
                let (delimiter, expands) = read_heredoc_delimiter(&mut chars);
                if !delimiter.is_empty() {
                    ctx.pending_heredocs.push((delimiter, strip_tabs, expands));
                }
                finish_word_ctx(&mut ctx);
            }
            '\'' | '"' => {
                ctx.word_quoted = true;
                ctx.quote = Some(character);
                ctx.word_started = true;
            }
            '\\' => ctx.escaped = true,
            '\n' => {
                finish_command_ctx(&mut commands, &mut ctx);
                // The bodies begin on the line after the redirection, in the
                // order the redirections appeared.
                for (delimiter, strip_tabs, expands) in std::mem::take(&mut ctx.pending_heredocs) {
                    let body = consume_heredoc_body(&mut chars, &delimiter, strip_tabs);
                    if expands {
                        // Quotes in expanding heredoc prose are literal; inside
                        // a substitution its own shell quoting applies normally.
                        commands.extend(lex_shell_context(&body, true));
                    }
                }
            }
            '>' => {
                let fd = if !ctx.word_quoted
                    && !ctx.word.is_empty()
                    && ctx.word.chars().all(|c| c.is_ascii_digit())
                {
                    let fd = ctx.word.parse::<u32>().unwrap_or(1);
                    ctx.word.clear();
                    ctx.word_started = false;
                    fd
                } else {
                    finish_word_ctx(&mut ctx);
                    1
                };
                read_output_redirect(&mut chars, &mut ctx, &mut commands, fd, false);
            }
            '&' if chars.peek() == Some(&'>') => {
                chars.next();
                finish_word_ctx(&mut ctx);
                read_output_redirect(&mut chars, &mut ctx, &mut commands, 1, true);
            }
            character if character.is_whitespace() => {
                finish_word_ctx(&mut ctx);
            }
            ';' | '&' | '|' => {
                // Treat both short and compound shell operators as command
                // boundaries. The second character of &&/|| is just another
                // delimiter and therefore yields no empty command.
                finish_command_ctx(&mut commands, &mut ctx);
            }
            '(' => {
                // Grouping parentheses are command boundaries at top level
                // too. Within $(), grouping depth distinguishes their closing
                // parenthesis from the substitution's own terminator.
                finish_command_ctx(&mut commands, &mut ctx);
                ctx.grouping_depth += 1;
            }
            ')' => {
                if ctx.grouping_depth > 0 {
                    finish_command_ctx(&mut commands, &mut ctx);
                    ctx.grouping_depth -= 1;
                } else if !stack.is_empty() {
                    close_substitution(&mut commands, &mut stack, &mut ctx);
                }
            }
            _ => {
                ctx.word.push(character);
                ctx.word_started = true;
            }
        }
    }

    // A trailing backslash is malformed shell, but retaining it gives the
    // caller a conservative best-effort token instead of silently dropping a
    // command word.
    if ctx.escaped {
        ctx.word.push('\\');
        ctx.word_started = true;
    }
    // An unterminated substitution never sees its `)`. Flush innermost-first
    // so a truncated `$(bao kv destroy ...` still reaches pack dispatch --
    // the conservative reading, mirroring the unterminated-heredoc stance.
    if !(heredoc && stack.is_empty()) {
        finish_command_ctx(&mut commands, &mut ctx);
    }
    while let Some(mut outer) = stack.pop() {
        // A heredoc still pending inside the truncated substitution has no
        // body to consume; dropping it mirrors a trailing redirection.
        if !(heredoc && stack.is_empty()) {
            finish_command_ctx(&mut commands, &mut outer);
        }
    }

    commands
}

/// Read the word naming a heredoc terminator, honouring `'X'` and `"X"`.
///
/// Quoting the delimiter suppresses expansion in the body; it does not change
/// where the body ends, so both forms yield the same terminator text.
fn read_heredoc_delimiter(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> (String, bool) {
    let mut delimiter = String::new();
    let mut quote = None;
    let mut expands = true;
    let mut ansi_quote = false;
    while let Some(&character) = chars.peek() {
        if quote.is_none()
            && (character.is_whitespace() || matches!(character, ';' | '&' | '|' | '<' | '>' | ')'))
        {
            break;
        }
        chars.next();
        if let Some(active) = quote {
            if character == active {
                quote = None;
                ansi_quote = false;
            } else if active == '\'' && ansi_quote && character == '\\' {
                delimiter.push_str(&read_ansi_delimiter_escape(chars));
            } else if active == '"'
                && character == '\\'
                && matches!(chars.peek(), Some('"' | '\\' | '$' | '`'))
            {
                if let Some(next) = chars.next() {
                    delimiter.push(next);
                }
            } else {
                delimiter.push(character);
            }
        } else if character == '$' && matches!(chars.peek(), Some('\'' | '"')) {
            expands = false;
            ansi_quote = chars.peek() == Some(&'\'');
        } else if matches!(character, '\'' | '"') {
            expands = false;
            quote = Some(character);
        } else if character == '\\' {
            expands = false;
            if let Some(next) = chars.next() {
                delimiter.push(next);
            }
        } else {
            delimiter.push(character);
        }
    }
    (delimiter, expands)
}

/// Decode bounded ANSI-C quote escapes in a heredoc delimiter. This performs
/// quote removal only, never expansion or command execution.
fn read_ansi_delimiter_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> String {
    let Some(c) = chars.next() else {
        return "\\".to_string();
    };
    let simple = match c {
        'a' => Some('\u{7}'),
        'b' => Some('\u{8}'),
        'e' | 'E' => Some('\u{1b}'),
        'f' => Some('\u{c}'),
        'n' => Some('\n'),
        'r' => Some('\r'),
        't' => Some('\t'),
        'v' => Some('\u{b}'),
        '\\' | '\'' | '"' => Some(c),
        _ => None,
    };
    if let Some(c) = simple {
        return c.to_string();
    }
    let (radix, limit, mut digits) = match c {
        'x' => (16, 2, String::new()),
        'u' => (16, 4, String::new()),
        'U' => (16, 8, String::new()),
        '0'..='7' => (8, 3, c.to_string()),
        _ => return format!("\\{c}"),
    };
    while digits.len() < limit && chars.peek().is_some_and(|next| next.is_digit(radix)) {
        digits.push(chars.next().expect("peeked delimiter digit"));
    }
    u32::from_str_radix(&digits, radix)
        .ok()
        .and_then(char::from_u32)
        .map(|value| value.to_string())
        .unwrap_or_else(|| format!("\\{c}{digits}"))
}

/// Recognize output handles lexically, without opening targets or resolving
/// symlinks. Repeated separators, dot segments and proc descriptor aliases
/// must not turn a visible output handle into an apparent regular file.
fn visible_output_path(target: &str) -> bool {
    let mut normalized = PathBuf::new();
    for component in Path::new(target).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            _ => normalized.push(component.as_os_str()),
        }
    }
    let target = normalized.to_string_lossy();
    matches!(
        target.as_ref(),
        "/dev/stdout" | "/dev/stderr" | "/dev/tty" | "/dev/console"
    ) || target.starts_with("/dev/fd/")
        || target.starts_with("/dev/pts/")
        || (target.starts_with("/proc/") && target.contains("/fd/"))
}

/// Follow descriptor copies in source order. Merely redirecting stderr does
/// not contain stdout, and copying stdout before/after a file redirect differs.
fn read_output_redirect(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    ctx: &mut LexContext,
    commands: &mut Vec<(Vec<String>, bool)>,
    fd: u32,
    both: bool,
) {
    let append = chars.peek() == Some(&'>');
    if append {
        chars.next();
    }
    let duplicate = chars.peek() == Some(&'&');
    if duplicate {
        chars.next();
    }
    while matches!(chars.peek(), Some(' ' | '\t')) {
        chars.next();
    }
    let mut target = String::new();
    let mut raw_target = String::new();
    let mut quote = None;
    let mut dynamic = false;
    while let Some(&c) = chars.peek() {
        if quote.is_none()
            && (c.is_whitespace() || matches!(c, ';' | '&' | '|' | '<' | '>' | '(' | ')'))
        {
            break;
        }
        chars.next();
        raw_target.push(c);
        if let Some(active) = quote {
            if c == active {
                quote = None;
            } else if c == '\\' && active == '"' {
                if let Some(next) = chars.next() {
                    raw_target.push(next);
                    target.push(next);
                }
            } else {
                dynamic |= active == '"' && matches!(c, '$' | '`');
                target.push(c);
            }
        } else if matches!(c, '\'' | '"') {
            quote = Some(c);
        } else if c == '\\' {
            if let Some(next) = chars.next() {
                raw_target.push(next);
                target.push(next);
            }
        } else {
            dynamic |= matches!(c, '$' | '`');
            target.push(c);
        }
    }
    if raw_target.contains("$(") {
        // A filename operand can itself run substitutions. Reuse the same
        // lexer with a harmless synthetic command to keep its quotes and
        // escapes intact; the synthetic token never matches a tool pack.
        commands.extend(lex_shell_commands_with_output(&format!(": {raw_target}")));
    }
    let contained = if duplicate {
        if target == "-" {
            true
        } else {
            target
                .parse::<u32>()
                .ok()
                .map(|other| {
                    ctx.output_fds
                        .get(&other)
                        .copied()
                        .unwrap_or(other == 1 && ctx.captured_stdout)
                })
                .unwrap_or(false)
        }
    } else {
        !dynamic && quote.is_none() && !target.is_empty() && !visible_output_path(&target)
    };
    let descriptor = if both {
        "&".to_string()
    } else if fd == 1 {
        String::new()
    } else {
        fd.to_string()
    };
    let operator = format!(
        "{descriptor}{}{}",
        if append { ">>" } else { ">" },
        if duplicate { "&" } else { "" }
    );
    ctx.redirect_words.extend([operator, target]);
    ctx.output_fds.insert(fd, contained);
    if both {
        ctx.output_fds.insert(2, contained);
    }
}

/// Collect heredoc prose through the exact terminator. The caller inspects
/// substitutions only when the delimiter permits expansion.
///
/// A line merely containing the terminator does not end the body. An
/// unterminated heredoc is malformed shell; consuming to end of input is the
/// conservative reading -- the alternative is resuming the lexer inside what
/// is still body text.
fn consume_heredoc_body(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    delimiter: &str,
    strip_tabs: bool,
) -> String {
    let mut body = String::new();
    loop {
        if chars.peek().is_none() {
            return body;
        }
        let mut line = String::new();
        for character in chars.by_ref() {
            if character == '\n' {
                break;
            }
            line.push(character);
        }
        let candidate = if strip_tabs {
            line.trim_start_matches('\t')
        } else {
            line.as_str()
        };
        if candidate == delimiter {
            return body;
        }
        body.push_str(candidate);
        body.push('\n');
    }
}

fn executable_basename(token: &str) -> &str {
    token.rsplit('/').next().unwrap_or(token)
}

fn option_name(token: &str) -> &str {
    token.split_once('=').map_or(token, |(name, _)| name)
}

/// Render a normalized command token for regex matching without losing the
/// boundary between an argument containing whitespace and a following
/// argument. Shell lexing has already removed the original quotes, so add a
/// minimal unambiguous representation back for command-regex consumers.
fn render_command_word(word: &str) -> String {
    if word.chars().any(char::is_whitespace) || word.is_empty() {
        format!("'{}'", word.replace('\'', "'\\''"))
    } else {
        word.to_string()
    }
}

/// Executable replacements must quote every shell metacharacter, including
/// punctuation that is harmless for regex matching but active in a shell.
fn quote_shell_word(word: &str) -> String {
    if !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c))
    {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

fn known_push_option(arg: &str) -> bool {
    matches!(
        arg,
        "--all"
            | "--branches"
            | "--prune"
            | "--mirror"
            | "--dry-run"
            | "-n"
            | "--porcelain"
            | "--delete"
            | "-d"
            | "--tags"
            | "--follow-tags"
            | "--atomic"
            | "--no-atomic"
            | "--signed"
            | "--no-signed"
            | "--verify"
            | "--no-verify"
            | "--force-if-includes"
            | "--no-force-if-includes"
            | "--set-upstream"
            | "-u"
            | "--thin"
            | "--no-thin"
            | "--ipv4"
            | "-4"
            | "--ipv6"
            | "-6"
            | "--progress"
            | "--quiet"
            | "-q"
            | "--verbose"
            | "-v"
            | "--no-recurse-submodules"
    ) || [
        "--push-option=",
        "--repo=",
        "--receive-pack=",
        "--exec=",
        "--recurse-submodules=",
        "--signed=",
        "-o",
    ]
    .iter()
    .any(|prefix| arg.starts_with(prefix) && arg.len() > prefix.len())
}

/// A deliberately bounded source map for rewrites. Complex expansions,
/// redirections and grouping are denied rather than reconstructed. Separators
/// and all original word spelling remain in the source; only proven option
/// spans are removed.
fn shell_word_spans(input: &str) -> Option<Vec<Vec<(String, usize, usize)>>> {
    let mut segments = Vec::new();
    let mut words = Vec::new();
    let mut word = String::new();
    let mut start = None;
    let mut quote = None;
    let mut escaped = false;
    for (index, c) in input.char_indices() {
        if escaped {
            if c == '\n' {
                return None;
            }
            word.push(c);
            escaped = false;
            continue;
        }
        if quote == Some('\'') {
            if c == '\'' {
                quote = None;
            } else {
                word.push(c);
            }
            continue;
        }
        if c == '\\' {
            start.get_or_insert(index);
            // Double-quote escapes have different rules; decline the rare
            // ambiguous form rather than changing an argument.
            if quote == Some('"') {
                return None;
            }
            escaped = true;
            continue;
        }
        if quote == Some('"') {
            if matches!(c, '$' | '`') {
                return None;
            }
            if c == '"' {
                quote = None;
            } else {
                word.push(c);
            }
            continue;
        }
        if matches!(
            c,
            '$' | '`' | '(' | ')' | '<' | '>' | '#' | '{' | '}' | '*' | '?' | '[' | '~'
        ) {
            return None;
        }
        if matches!(c, '\'' | '"') {
            start.get_or_insert(index);
            quote = Some(c);
        } else if c.is_whitespace() || matches!(c, ';' | '&' | '|') {
            if let Some(begin) = start.take() {
                words.push((std::mem::take(&mut word), begin, index));
            }
            if (c == '\n' || matches!(c, ';' | '&' | '|')) && !words.is_empty() {
                segments.push(std::mem::take(&mut words));
            }
        } else {
            start.get_or_insert(index);
            word.push(c);
        }
    }
    if escaped || quote.is_some() {
        return None;
    }
    if let Some(begin) = start {
        words.push((word, begin, input.len()));
    }
    if !words.is_empty() {
        segments.push(words);
    }
    Some(segments)
}

fn render_command(token: &CommandToken) -> String {
    std::iter::once(token.executable.as_str())
        .chain(token.args.iter().map(String::as_str))
        .map(render_command_word)
        .collect::<Vec<_>>()
        .join(" ")
}

fn skip_options(tokens: &[String], mut index: usize, options_with_values: &[&str]) -> usize {
    while index < tokens.len() {
        let token = tokens[index].as_str();
        if token == "--" {
            return index + 1;
        }
        if !token.starts_with('-') || token == "-" {
            break;
        }

        let consumes_next =
            options_with_values.contains(&option_name(token)) && !token.contains('=');
        index += 1;
        if consumes_next && index < tokens.len() {
            index += 1;
        }
    }
    index
}

fn strip_command_prefixes(
    tokens: &[String],
    env_assign_pattern: &Regex,
    ignored_prefixes: &[String],
) -> usize {
    let mut index = 0;

    loop {
        while index < tokens.len() && env_assign_pattern.is_match(&tokens[index]) {
            index += 1;
        }
        if index >= tokens.len() {
            break;
        }

        let prefix = executable_basename(&tokens[index]);
        match prefix {
            "sudo" => {
                index += 1;
                index = skip_options(
                    tokens,
                    index,
                    &[
                        "-u",
                        "--user",
                        "-g",
                        "--group",
                        "-C",
                        "--chdir",
                        "-R",
                        "--chroot",
                        "-r",
                        "--role",
                        "-t",
                        "--type",
                        "-p",
                        "--prompt",
                        "-T",
                        "--command-timeout",
                    ],
                );
            }
            "env" => {
                index += 1;
                index = skip_options(
                    tokens,
                    index,
                    &["-u", "--unset", "-C", "--chdir", "-S", "--split-string"],
                );
            }
            // `timeout DURATION COMMAND ...` — the duration is a mandatory
            // operand sitting between the options and the wrapped command.
            // `-k/--kill-after` and `-s/--signal` consume a value (attached
            // `-k5s`/`-sKILL` forms skip alone and land on the duration, which
            // is still correct); `--preserve-status`, `--foreground` and
            // `-v/--verbose` are valueless.
            "timeout" => {
                index += 1;
                index = skip_options(tokens, index, &["-k", "--kill-after", "-s", "--signal"]);
                if index < tokens.len() {
                    index += 1; // the duration operand
                }
            }
            // `xargs [OPTIONS] COMMAND [INITIAL-ARGS] ...` — the wrapped
            // command is everything after the xargs options. Every GNU
            // option that consumes a separate value is listed; attached
            // forms (`-I{}`, `-eEOF`, `-l2`) skip as single unknown options
            // and still land on the command.
            "xargs" => {
                index += 1;
                index = skip_options(
                    tokens,
                    index,
                    &[
                        "-a",
                        "--arg-file",
                        "-d",
                        "--delimiter",
                        "-E",
                        "--eof",
                        "-I",
                        "-L",
                        "--max-lines",
                        "-n",
                        "--max-args",
                        "-P",
                        "--max-procs",
                        "-s",
                        "--max-chars",
                    ],
                );
            }
            // `nice [-n ADJUSTMENT] COMMAND ...` — attached `-n10` and the
            // obsolescent `nice -10 cmd` form skip as single options and
            // land directly on the command.
            "nice" => {
                index += 1;
                index = skip_options(tokens, index, &["-n", "--adjustment"]);
            }
            _ if ignored_prefixes.iter().any(|ignored| ignored == prefix) => {
                index += 1;
                index = skip_options(tokens, index, &["-a", "--argv0", "--format", "-f"]);
            }
            _ => break,
        }
    }

    index
}

fn command_token_from_words(
    words: Vec<String>,
    env_assign_pattern: &Regex,
    ignored_prefixes: &[String],
) -> Option<CommandToken> {
    let executable_index = strip_command_prefixes(&words, env_assign_pattern, ignored_prefixes);
    let executable = words.get(executable_index)?;

    Some(CommandToken {
        executable: executable_basename(executable).to_string(),
        args: words[executable_index + 1..].to_vec(),
    })
}

/// Shell basenames whose `-c` operand is itself a shell command line. `-c`
/// means "read commands from the next operand" across the whole POSIX
/// family, so one scanner covers all of them.
const SHELL_PAYLOAD_BASENAMES: [&str; 6] = ["sh", "bash", "dash", "ash", "zsh", "ksh"];

/// Nesting cap for payloads that themselves contain `sh -c`. A payload
/// strictly contains its own nested payload, so recursion terminates without
/// this; the cap only bounds the work a pathological input can ask for.
const SHELL_PAYLOAD_MAX_DEPTH: usize = 8;

/// The command string a `sh -c`-style invocation executes.
enum ShellPayload {
    /// A separate argv operand (`sh -c '…'`), indexed into the token's args.
    Operand(usize),
    /// Glued to the flag cluster by quote removal: the shell lexes
    /// `sh -c'kubectl delete pod x'` into the single word `-ckubectl …`,
    /// so the operand rides inside the option cluster.
    Attached(String),
}

/// Locate the command string a shell's `-c` flag will execute.
///
/// Returns `None` when the shell is not reading commands from a string at
/// all: no `-c` is present, a script path comes first, `--` ends the
/// options, or the option shape is not modeled. `None` fails open — the
/// token evaluates as the bare shell and the payload stays invisible —
/// which is the same standing trade `strip_command_prefixes` makes for
/// option tables it does not fully model.
fn shell_payload_operand(args: &[String]) -> Option<ShellPayload> {
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--" {
            // Everything after `--` is a script path, even if it reads `-c`.
            return None;
        }
        if let Some(long) = arg.strip_prefix("--") {
            match long {
                // The one long option that consumes a separate operand.
                "rcfile" => index += 2,
                // Valueless invocation modifiers.
                "noprofile" | "norc" | "posix" | "restricted" | "verbose" | "noediting"
                | "debugger" | "login" => index += 1,
                // Unknown long option (including --help/--version): the
                // shell exits without running anything, so there is no
                // payload to find.
                _ => return None,
            }
            continue;
        }
        let Some(cluster) = arg.strip_prefix('-') else {
            // A non-option word is a script path; a shell running a file
            // takes no command-string operand.
            return None;
        };
        if cluster.is_empty() {
            // `sh -` reads the script from stdin, not from argv.
            return None;
        }
        // Walk the cluster's flag letters. The first value-consuming flag
        // decides: `c` takes the command string — consuming the rest of the
        // cluster, which is where quote removal leaves the payload of a
        // glued `sh -c'…'` word — or, when nothing follows in the cluster,
        // the next operand. `o`/`O` (set -o / shopt) take an option name
        // the same way. Everything else in the shells above is valueless.
        // A non-letter before any value flag (digits, `=` and the like) is
        // not a modeled option shape; past the `c` the bytes are payload
        // and are not validated.
        let mut consumed_next = false;
        let mut value_flag_found = false;
        for (offset, flag) in cluster.char_indices() {
            if !flag.is_ascii_alphabetic() {
                return None;
            }
            match flag {
                'c' => {
                    let attached = cluster[offset + 1..].to_string();
                    if attached.is_empty() {
                        return if index + 1 < args.len() {
                            Some(ShellPayload::Operand(index + 1))
                        } else {
                            // `-c` with no operand: the shell errors, so
                            // nothing runs and there is no payload.
                            None
                        };
                    }
                    return Some(ShellPayload::Attached(attached));
                }
                'o' | 'O' => {
                    consumed_next = offset + 1 >= cluster.len();
                    value_flag_found = true;
                    break;
                }
                _ => {}
            }
        }
        if value_flag_found {
            index += if consumed_next { 2 } else { 1 };
        } else {
            index += 1;
        }
    }
    None
}

/// Expand a segmented token that turns out to be `sh -c 'payload'` into the
/// shell token plus the command tokens the payload itself contains.
///
/// The payload is, by the shell's own semantics, a command line: the shell
/// will lex and execute exactly that string, so re-lexing it here with the
/// ordinary lexer is attribution, not approximation. Expansion composes with
/// prefix stripping in both directions — `sudo bash -c '…'` reaches the
/// payload because sudo was already unwrapped, and a payload of
/// `timeout 30 kubectl …` is itself prefix-stripped by the recursive
/// `command_token_from_words`.
fn expand_shell_payload_tokens_with_output(
    token: CommandToken,
    contained: bool,
    env_assign_pattern: &Regex,
    ignored_prefixes: &[String],
    depth: usize,
) -> Vec<(CommandToken, bool)> {
    let payload = if depth < SHELL_PAYLOAD_MAX_DEPTH
        && SHELL_PAYLOAD_BASENAMES.contains(&token.executable.as_str())
    {
        match shell_payload_operand(&token.args) {
            Some(ShellPayload::Operand(i)) => token.args.get(i).cloned(),
            Some(ShellPayload::Attached(text)) => Some(text),
            None => None,
        }
    } else {
        None
    };
    let Some(payload) = payload else {
        return vec![(token, contained)];
    };

    let mut expanded = vec![(token, contained)];
    for (words, inner_contained) in lex_shell_commands_with_output(&payload) {
        if let Some(inner) = command_token_from_words(words, env_assign_pattern, ignored_prefixes) {
            expanded.extend(expand_shell_payload_tokens_with_output(
                inner,
                inner_contained,
                env_assign_pattern,
                ignored_prefixes,
                depth + 1,
            ));
        }
    }
    expanded
}

/// Engine: command-mode input acquisition, segmentation, and pack dispatch
pub struct Engine {
    /// Detects env assignments like VAR=value or FOO_BAR=value
    env_assign_pattern: Option<Regex>,
    /// Prefixes to skip: sudo, command, exec, time, nohup. (sudo and env
    /// additionally get dedicated option-skipping in
    /// `strip_command_prefixes`, as do timeout, xargs and nice — wrappers
    /// whose options or operands need per-command handling. A `sh -c`-style
    /// payload is not a prefix but a nested command line, and is expanded
    /// after prefix stripping by `expand_shell_payload_tokens`.)
    ignored_prefixes: Vec<String>,
    /// Loaded rule packs (pack_id -> Pack)
    packs: HashMap<String, crate::rule_pack::Pack>,
    /// tool_keywords -> pack_id mapping for fast dispatch
    keyword_index: HashMap<String, Vec<String>>,
    /// Rule IDs exempted by the currently verified per-repository override.
    /// This is populated only by `load_verified_override`; there is no public
    /// raw-ID bypass.
    exempted_rule_ids: HashSet<String>,
    /// Once an in-process failure occurs, subsequent checks use the selected
    /// availability-failure posture for the lifetime of this invocation.
    fail_open: bool,
    /// Fail-closed mode: when enabled, guard-availability failures result in
    /// deny instead of allow.  The normal source is the administrator-owned
    /// graduated policy state; the legacy environment variable is retained as
    /// a stricter local/test override.
    fail_closed: bool,
    /// Optional telemetry store for recording evaluation results
    telemetry_store: Option<std::sync::Arc<std::sync::Mutex<crate::telemetry::TelemetryStore>>>,
    /// Optional session ID for correlation across evaluations
    session_id: Option<String>,
    /// Optional declared harness identity for evaluation telemetry. Set by
    /// the hook front end's adapter contract; a closed non-secret enum (see
    /// `crate::adapter`), so nothing free-form can reach a record.
    harness: Option<crate::adapter::HarnessId>,
    /// Optional release reference for this evaluation session
    release_ref: Option<String>,
    /// Optional state store for Tier 2 cross-invocation state tracking
    state_store: Option<std::sync::Arc<crate::state_store::StateStore>>,
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

impl Engine {
    /// Create a new Engine with default segmentation patterns
    pub fn new() -> Self {
        // Match env variable assignments: starts with letter or underscore, followed by alphanumerics/underscores, then =
        // Pattern: ^[A-Za-z_][A-Za-z0-9_]*=
        let env_assign_pattern = Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*=").ok();

        let ignored_prefixes = vec![
            "sudo".to_string(),
            "command".to_string(),
            "exec".to_string(),
            "time".to_string(),
            "nohup".to_string(),
        ];

        // Read the durable policy once at process start.  A missing or
        // unreadable policy is deliberately fail-open so a configuration
        // problem cannot wedge the fleet before an operator can repair it.
        let policy_store = PolicyStore::from_env();
        let durable_fail_closed = match policy_store.load() {
            Ok(state) => state.is_fail_closed(),
            Err(error) => {
                eprintln!(
                    "Engine: fail-open: unable to read fail-closed policy {} ({error:#})",
                    policy_store.path().display()
                );
                false
            }
        };
        let legacy_fail_closed = std::env::var(LEGACY_FAIL_CLOSED_ENV)
            .map(|val| val == "1" || val.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        let fail_closed = durable_fail_closed || legacy_fail_closed;

        Self {
            env_assign_pattern,
            ignored_prefixes,
            packs: HashMap::new(),
            keyword_index: HashMap::new(),
            exempted_rule_ids: HashSet::new(),
            fail_open: false,
            fail_closed,
            telemetry_store: None,
            session_id: None,
            harness: None,
            release_ref: None,
            state_store: None,
        }
    }

    /// Set the telemetry store for recording evaluation results
    pub fn with_telemetry_store(
        mut self,
        store: std::sync::Arc<std::sync::Mutex<crate::telemetry::TelemetryStore>>,
    ) -> Self {
        self.telemetry_store = Some(store);
        self
    }

    /// Set the session ID for correlation across evaluations
    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    /// Declare which harness adapter is calling, for evaluation telemetry.
    ///
    /// The identity is the adapter contract's closed [`HarnessId`] enum, so
    /// the recorded value is always one of its non-secret slugs and never
    /// anything derived from the payload. `None` (the default) means the
    /// invocation declared no harness and none is recorded. Wire-level
    /// rules: `docs/notes/harness-adapter-contract.md`.
    pub fn with_harness(mut self, harness: Option<crate::adapter::HarnessId>) -> Self {
        self.harness = harness;
        self
    }

    /// Set the release reference for this evaluation session
    pub fn with_release_ref(mut self, release_ref: impl Into<String>) -> Self {
        self.release_ref = Some(release_ref.into());
        self
    }

    /// Set the state store for Tier 2 cross-invocation state tracking
    pub fn with_state_store(
        mut self,
        store: std::sync::Arc<crate::state_store::StateStore>,
    ) -> Self {
        self.state_store = Some(store);
        self
    }

    /// Override the loaded policy for an embedding application or a focused
    /// test.  This is intentionally an in-memory setting; production policy
    /// changes must go through the durable policy store.
    pub fn with_fail_closed(mut self, enabled: bool) -> Self {
        self.fail_closed = enabled;
        self
    }

    /// Return the availability-failure posture used by this process.
    pub fn fail_closed(&self) -> bool {
        self.fail_closed
    }

    /// Whether this engine observed an availability failure while loading or
    /// evaluating the current invocation.  The hook boundary uses this signal
    /// to record caught guard faults in the durable health store; a normal rule
    /// denial does not set it.
    pub fn has_guard_failure(&self) -> bool {
        self.fail_open
    }

    /// Get the current session ID
    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    /// Get the current release reference
    pub fn release_ref(&self) -> Option<&str> {
        self.release_ref.as_deref()
    }

    /// Detect and mark state changes for Tier 2 predicates.
    ///
    /// This handles commands that need to update session state for
    /// cross-invocation enforcement:
    /// - git pull: marks that pull has occurred (enables flush)
    /// - bead/bf sync flush-only: marks that flush has occurred (enables repair)
    /// - bead/bf doctor --repair: no marking (consumes the flush mark, doesn't produce one)
    ///
    /// Returns Ok(true) if the command was a state-changing operation and was marked.
    pub fn mark_command_state_if_needed(&self, source: &CommandSource) -> Result<bool> {
        let command = match source {
            CommandSource::Hook(cmd) => cmd.clone(),
            CommandSource::Argv(argv) => argv.join(" "),
        };

        let state_store = match &self.state_store {
            Some(store) => store,
            None => return Ok(false),
        };

        // Check for git pull (enables future flush operations)
        let is_git_pull = command.contains("git pull") || command.contains("git fetch");
        if is_git_pull && !command.contains("--help") {
            state_store.mark_git_pull()?;
            return Ok(true);
        }

        // Check for bead/bf sync flush-only (enables future repair operations)
        let is_flush = command.contains("sync") && command.contains("flush-only");
        if is_flush {
            state_store.mark_flush()?;
            return Ok(true);
        }

        // Note: bead/bf doctor --repair consumes the flush mark but doesn't produce one.
        // The predicate enforces ordering; we don't need to track repair itself.

        Ok(false)
    }

    fn mark_fail_open(&mut self, reason: &str) {
        self.fail_open = true;
        report_failure(self.fail_closed, reason);
    }

    fn should_fail_open(&self) -> bool {
        self.fail_open
    }

    fn should_fail_closed(&self) -> bool {
        self.fail_open && self.fail_closed
    }

    /// Read input from PreToolUse JSON on stdin (hook mode)
    ///
    /// Returns the appropriate InputSource:
    /// - CommandSource for Bash tool calls
    /// - ContentSource for Write/Edit tool calls
    /// - None for unrecognized tools
    pub fn read_from_stdin(&self) -> Result<Option<InputSource>> {
        let Some((input, _)) = self.read_pre_tool_use_payload_from_stdin()? else {
            return Ok(None);
        };

        Ok(self.input_source_from_pre_tool_use_fail_open(input))
    }

    /// Top-level fail-open boundary for one stage of the hook detection
    /// pipeline.
    ///
    /// Runs `pipeline` and collapses every in-process failure into `None` --
    /// the value every hook caller routes to a plain allow. A structured
    /// [`PreToolUseError`] (input that never parsed) and a panic from inside
    /// the patch parser or the path matcher (input they did not anticipate)
    /// are treated identically: the fault is reported and the write is never
    /// blocked by the guard's own failure. Evaluation-stage failures have
    /// their own `catch_unwind` boundary in [`Self::evaluate_content`], which
    /// additionally honors an operator's fail-closed policy; the stages this
    /// wraps run before any decision exists, so there is nothing to preserve.
    fn fail_open_boundary<T>(
        &self,
        stage: &str,
        pipeline: impl FnOnce() -> PreToolUseResult<T>,
    ) -> Option<T> {
        match catch_unwind(AssertUnwindSafe(pipeline)) {
            Ok(Ok(value)) => Some(value),
            Ok(Err(error)) => {
                report_failure(self.fail_closed, &format!("{stage} failed: {error}"));
                None
            }
            Err(_) => {
                report_failure(self.fail_closed, &format!("{stage} panicked"));
                None
            }
        }
    }

    /// Convert a validated PreToolUse input into an [`InputSource`], failing
    /// open.
    ///
    /// This is the boundary the `icg hook` front-end wraps its whole
    /// predicate+detection pipeline in after the stdin read: any error or
    /// panic inside `apply_patch` normalization or the `.github/workflows`
    /// path matcher on input they did not anticipate yields `None` -- which
    /// the hook front-end renders as a plain allow -- instead of crashing the
    /// hook or blocking the write. Only a genuinely parsed
    /// Write/Edit/Bash/apply_patch call returns `Some`; an unrecognized tool
    /// name is also fail-open by contract and returns `None`.
    pub fn input_source_from_pre_tool_use_fail_open(
        &self,
        input: PreToolUseInput,
    ) -> Option<InputSource> {
        self.fail_open_boundary("hook input conversion", || {
            Self::input_source_from_pre_tool_use(input)
        })
        .flatten()
    }

    /// Read the validated PreToolUse input together with its original JSON
    /// tool-input object. The typed input intentionally models only fields the
    /// engine evaluates, while the raw object lets the hook preserve any
    /// harness-specific fields in an `updatedInput` response.
    pub fn read_pre_tool_use_payload_from_stdin(
        &self,
    ) -> Result<Option<(PreToolUseInput, serde_json::Value)>> {
        let result = catch_unwind(AssertUnwindSafe(|| self.read_pre_tool_use_payload_inner()));
        match result {
            Ok(Ok(input)) => Ok(Some(input)),
            Ok(Err(error)) => {
                report_failure(self.fail_closed, &format!("stdin input failure: {error}"));
                Ok(None)
            }
            Err(_) => {
                report_failure(self.fail_closed, "stdin input panicked");
                Ok(None)
            }
        }
    }

    fn read_pre_tool_use_payload_inner(&self) -> Result<(PreToolUseInput, serde_json::Value)> {
        use std::io::{self, Read};

        let mut input = String::new();
        io::stdin()
            .read_to_string(&mut input)
            .context("Failed to read stdin")?;

        // Parse and validate the JSON input
        let raw: serde_json::Value =
            serde_json::from_str(&input).context("Failed to parse hook input JSON")?;
        let parsed = Self::parse_and_validate_pre_tool_use(&input)?;
        let tool_input = raw
            .get("toolInput")
            .or_else(|| raw.get("tool_input"))
            .cloned()
            .unwrap_or(serde_json::Value::Null);

        Ok((parsed, tool_input))
    }

    /// Read Cursor's `beforeShellExecution` payload from stdin and shape it
    /// as the PreToolUse input the shared hook front end already evaluates:
    /// the event's `command` field becomes a `Shell` tool call.
    ///
    /// The event's payload is `{command, cwd, sandbox}` with **no
    /// `tool_name`**, so the plain PreToolUse reader would reject it and the
    /// call would fail open unchecked; this reader is the event's admission
    /// path. The fail-open posture is the stdin boundary's: input that is
    /// not valid JSON, or carries no non-empty `command`, is reported on
    /// stderr (naming the fail-open mode) and yields `None` -- the front end
    /// then renders a plain allow. The raw payload travels with the shaped
    /// input so a response can preserve the event's own fields.
    pub fn read_before_shell_execution_payload_from_stdin(
        &self,
    ) -> Result<Option<(PreToolUseInput, serde_json::Value)>> {
        use std::io::{self, Read};

        let result = catch_unwind(AssertUnwindSafe(|| {
            let mut input = String::new();
            io::stdin()
                .read_to_string(&mut input)
                .context("Failed to read stdin")?;
            self.shape_shell_execution_payload(&input)
        }));
        match result {
            Ok(Ok(input)) => Ok(input),
            Ok(Err(error)) => {
                report_failure(self.fail_closed, &format!("stdin input failure: {error}"));
                Ok(None)
            }
            Err(_) => {
                report_failure(self.fail_closed, "stdin input panicked");
                Ok(None)
            }
        }
    }

    /// Shape one already-read `beforeShellExecution` payload. Split from the
    /// stdin read so the admission rules are unit-testable; the caller owns
    /// the fail-open boundary.
    fn shape_shell_execution_payload(
        &self,
        input: &str,
    ) -> Result<Option<(PreToolUseInput, serde_json::Value)>> {
        let raw: serde_json::Value =
            serde_json::from_str(input).context("Failed to parse hook input JSON")?;
        let command = raw
            .get("command")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .filter(|command| !command.trim().is_empty())
            .context("beforeShellExecution payload carries no non-empty 'command'")?;

        let shaped = PreToolUseInput {
            tool_name: "Shell".to_string(),
            tool_input: ToolInput {
                command: Some(command),
                file_path: None,
                content: None,
                old_string: None,
                new_string: None,
                encoding: None,
                mime_type: None,
            },
            id: None,
            timestamp: None,
            session_id: None,
        };
        Ok(Some((shaped, raw)))
    }

    /// Read OpenCode's `tool.execute.before` payload from stdin and shape it
    /// as the PreToolUse input the shared hook front end already evaluates:
    /// OpenCode's `tool` becomes the tool name and its `args` object the
    /// tool input.
    ///
    /// OpenCode's hook payload is `{tool, sessionID, callID}` plus the
    /// mutable `args` object -- never `tool_name`/`tool_input` -- so the
    /// plain PreToolUse reader would reject it and every call would fail
    /// open unchecked; this reader is the admission path. The payload
    /// travels from the ICG plugin, which serializes the hook's own input
    /// and output objects; OpenCode's camelCase `args` spellings
    /// (`filePath`, `oldString`, `newString`) are the aliases the tool-input
    /// deserializer already reads. The `args` object is what travels with
    /// the shaped input -- not the whole payload -- because a rewrite
    /// replacement is a replacement *for the args*, and the plugin applies
    /// it by copying its properties onto its `output.args` in place; the
    /// `tool`/`sessionID`/`callID` envelope must never leak into it.
    ///
    /// The fail-open posture is the stdin boundary's: input that is not
    /// valid JSON, carries no non-empty `tool`, or carries an `args` that is
    /// not a tool-input object is reported on stderr (naming the fail-open
    /// mode) and yields `None` -- the front end then renders a plain allow.
    /// An absent `args` is tolerated as an empty tool input, which leaves an
    /// unmodeled tool quietly unsupported while a modeled one (e.g. `bash`
    /// with no command) fails classification with its diagnostic.
    pub fn read_opencode_payload_from_stdin(
        &self,
    ) -> Result<Option<(PreToolUseInput, serde_json::Value)>> {
        use std::io::{self, Read};

        let result = catch_unwind(AssertUnwindSafe(|| {
            let mut input = String::new();
            io::stdin()
                .read_to_string(&mut input)
                .context("Failed to read stdin")?;
            self.shape_opencode_payload(&input)
        }));
        match result {
            Ok(Ok(input)) => Ok(input),
            Ok(Err(error)) => {
                report_failure(self.fail_closed, &format!("stdin input failure: {error}"));
                Ok(None)
            }
            Err(_) => {
                report_failure(self.fail_closed, "stdin input panicked");
                Ok(None)
            }
        }
    }

    /// Shape one already-read `tool.execute.before` payload. Split from the
    /// stdin read so the admission rules are unit-testable; the caller owns
    /// the fail-open boundary.
    fn shape_opencode_payload(
        &self,
        input: &str,
    ) -> Result<Option<(PreToolUseInput, serde_json::Value)>> {
        let raw: serde_json::Value =
            serde_json::from_str(input).context("Failed to parse hook input JSON")?;
        let tool = raw
            .get("tool")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .filter(|tool| !tool.trim().is_empty())
            .context("tool.execute.before payload carries no non-empty 'tool'")?;
        let session_id = raw
            .get("sessionID")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        let args = raw.get("args").cloned().unwrap_or(serde_json::Value::Null);
        let tool_input = match args {
            serde_json::Value::Null => ToolInput {
                command: None,
                file_path: None,
                content: None,
                old_string: None,
                new_string: None,
                encoding: None,
                mime_type: None,
            },
            args => serde_json::from_value(args).context("'args' is not a tool-input object")?,
        };

        let shaped = PreToolUseInput {
            tool_name: tool,
            tool_input,
            id: None,
            timestamp: None,
            session_id,
        };
        let original_args = raw.get("args").cloned().unwrap_or(serde_json::Value::Null);
        Ok(Some((shaped, original_args)))
    }

    /// Read command from PreToolUse JSON on stdin (legacy method for backward compatibility)
    ///
    /// Returns None if the input isn't a Bash command (e.g., Write/Edit)
    #[deprecated(note = "Use read_from_stdin() which returns InputSource instead")]
    pub fn read_command_from_stdin(&self) -> Result<Option<CommandSource>> {
        match self.read_from_stdin()? {
            Some(InputSource::Command(cmd)) => Ok(Some(cmd)),
            Some(InputSource::Content(_)) | Some(InputSource::ContentBatch(_)) => Ok(None),
            None => Ok(None),
        }
    }

    /// Parse and validate PreToolUse JSON input
    ///
    /// This function performs comprehensive validation of the JSON input
    /// and returns a strongly-typed PreToolUseInput struct.
    pub fn parse_and_validate_pre_tool_use(input: &str) -> PreToolUseResult<PreToolUseInput> {
        // Step 1: Parse JSON
        let parsed: PreToolUseInput = serde_json::from_str(input)
            .map_err(|e| PreToolUseError::InvalidJson(format!("JSON parse error: {}", e)))?;

        // Step 2: Validate tool name
        let tool_name = &parsed.tool_name;
        if tool_name.is_empty() {
            return Err(PreToolUseError::MissingField("toolName".to_string()));
        }

        // Validate known tool names
        match tool_name.as_str() {
            "Bash" | "Shell" | "Write" | "Edit" | "apply_patch"
            // Gemini CLI's BeforeTool spellings of the same three actions
            // (run_shell_command, write_file, replace -- docs/reference/tools
            // in google-gemini/gemini-cli, v0.60.0, checked 2026-09-18).
            | "run_shell_command" | "write_file" | "replace"
            // OpenCode's registered tool names for the same three actions
            // (bash, write, edit -- the 1.18.29 tool registry, pinned in
            // docs/research/opencode-1.18.29-plugin-surface.md §4.4).
            | "bash" | "write" | "edit" => {
                // Known tools - continue validation
            }
            _ => {
                // Unknown tool - this is not necessarily an error, but we should log it
                // For now, we'll allow it through (fail-open for unknown tools)
            }
        }

        // Step 3: Validate tool input based on tool type
        Self::validate_tool_input(tool_name, &parsed.tool_input)?;

        Ok(parsed)
    }

    /// Validate tool input based on tool type
    ///
    /// Harnesses share field shapes across aliases: `run_shell_command`
    /// (Gemini CLI) carries the same `command` payload as `Bash`,
    /// `write_file` the same `file_path`/`content` pair as `Write`, and
    /// `replace` the same `old_string`/`new_string` pair as `Edit`.
    fn validate_tool_input(tool_name: &str, input: &ToolInput) -> PreToolUseResult<()> {
        match tool_name {
            // Cursor names its shell tool `Shell`, Gemini CLI names it
            // `run_shell_command`, and OpenCode names it `bash`; the payload
            // shape is the Bash shape (`command`), so all four spellings
            // validate identically.
            "Bash" | "Shell" | "run_shell_command" | "bash" => {
                if input.command.is_none() {
                    return Err(PreToolUseError::InvalidInput {
                        tool: tool_name.to_string(),
                        reason: "missing 'command' field".to_string(),
                    });
                }
                // Additional validation for command
                if let Some(ref cmd) = input.command {
                    if cmd.trim().is_empty() {
                        return Err(PreToolUseError::InvalidInput {
                            tool: tool_name.to_string(),
                            reason: "command cannot be empty".to_string(),
                        });
                    }
                }
            }
            // OpenCode's `write` and `edit` carry the same shapes as
            // `Write`/`Edit`, spelled camelCase (`filePath`, `oldString`,
            // `newString`) -- the aliases the deserializer already reads.
            "Write" | "write_file" | "write" => {
                if input.file_path.is_none() {
                    return Err(PreToolUseError::InvalidInput {
                        tool: tool_name.to_string(),
                        reason: "missing 'filePath' field".to_string(),
                    });
                }
                // A full-file write carries `content`. Cursor also delivers
                // its *edits* under the `Write` tool name, shaped as an old /
                // new string pair -- both spellings are accepted here and
                // classified as an Edit below, so an edit-shaped Write is
                // evaluated rather than rejected (a rejection would fail the
                // whole payload open at the stdin boundary).
                let is_edit_shape = input.old_string.is_some() && input.new_string.is_some();
                if input.content.is_none() && !is_edit_shape {
                    return Err(PreToolUseError::InvalidInput {
                        tool: tool_name.to_string(),
                        reason: "missing 'content' field".to_string(),
                    });
                }
            }
            "Edit" | "replace" | "edit" => {
                if input.file_path.is_none() {
                    return Err(PreToolUseError::InvalidInput {
                        tool: tool_name.to_string(),
                        reason: "missing 'filePath' field".to_string(),
                    });
                }
                if input.old_string.is_none() || input.new_string.is_none() {
                    return Err(PreToolUseError::InvalidInput {
                        tool: tool_name.to_string(),
                        reason: "Edit requires both 'oldString' and 'newString' fields".to_string(),
                    });
                }
            }
            "apply_patch" => {
                if input.command.is_none() {
                    return Err(PreToolUseError::InvalidInput {
                        tool: tool_name.to_string(),
                        reason: "missing 'command' field".to_string(),
                    });
                }
                if let Some(command) = input.command.as_deref() {
                    if command.trim().is_empty() {
                        return Err(PreToolUseError::InvalidInput {
                            tool: tool_name.to_string(),
                            reason: "command cannot be empty".to_string(),
                        });
                    }
                }
            }
            _ => {
                // Unknown tool - no specific validation
            }
        }

        Ok(())
    }

    /// Convert PreToolUseInput to InputSource
    ///
    /// Maps the validated PreToolUse input to the appropriate InputSource
    /// for engine evaluation. The tool-name vocabulary is the union of the
    /// shipped harnesses' spellings: Claude Code / Codex CLI name the same
    /// three actions `Bash`/`Write`/`Edit`, Cursor names its shell tool
    /// `Shell` and delivers edits under `Write`, Gemini CLI names them
    /// `run_shell_command`/`write_file`/`replace`, OpenCode names them
    /// `bash`/`write`/`edit`, and Codex's `apply_patch` arrives as patch
    /// text. An unknown name classifies to `None`, which the hook treats as
    /// fail-open allow.
    pub fn input_source_from_pre_tool_use(
        input: PreToolUseInput,
    ) -> PreToolUseResult<Option<InputSource>> {
        match input.tool_name.as_str() {
            // Cursor names its shell tool `Shell`, Gemini CLI names it
            // `run_shell_command`, and OpenCode names it `bash`; the payload
            // is the Bash shape, so all four spellings classify as a
            // command.
            "Bash" | "Shell" | "run_shell_command" | "bash" => {
                let command =
                    input
                        .tool_input
                        .command
                        .ok_or_else(|| PreToolUseError::InvalidInput {
                            tool: input.tool_name.clone(),
                            reason: "missing command".to_string(),
                        })?;

                Ok(Some(InputSource::Command(CommandSource::Hook(command))))
            }
            // OpenCode's `write` carries the camelCase Write shape, and its
            // `edit` the camelCase Edit shape (`filePath`, `oldString`,
            // `newString`) -- the aliases the deserializer already reads.
            "Write" | "write_file" | "write" => {
                let file_path =
                    input
                        .tool_input
                        .file_path
                        .ok_or_else(|| PreToolUseError::InvalidInput {
                            tool: input.tool_name.clone(),
                            reason: "missing file_path".to_string(),
                        })?;

                // A full-file write carries `content`; an edit-shaped Write
                // (Cursor delivers its edits under the `Write` tool name)
                // carries the old/new string pair and classifies as an Edit
                // so the introduced content is evaluated (§3.2 of the
                // adapter contract).
                if let Some(content) = input.tool_input.content {
                    Ok(Some(InputSource::Content(ContentSource::Write {
                        file_path,
                        content,
                    })))
                } else if let (Some(old_content), Some(new_content)) =
                    (input.tool_input.old_string, input.tool_input.new_string)
                {
                    Ok(Some(InputSource::Content(ContentSource::Edit {
                        file_path,
                        old_content,
                        new_content,
                    })))
                } else {
                    Err(PreToolUseError::InvalidInput {
                        tool: input.tool_name.clone(),
                        reason: "missing content".to_string(),
                    })
                }
            }
            "Edit" | "replace" | "edit" => {
                let file_path =
                    input
                        .tool_input
                        .file_path
                        .ok_or_else(|| PreToolUseError::InvalidInput {
                            tool: "Edit".to_string(),
                            reason: "missing file_path".to_string(),
                        })?;

                let old_content =
                    input
                        .tool_input
                        .old_string
                        .ok_or_else(|| PreToolUseError::InvalidInput {
                            tool: "Edit".to_string(),
                            reason: "missing old_string".to_string(),
                        })?;

                let new_content =
                    input
                        .tool_input
                        .new_string
                        .ok_or_else(|| PreToolUseError::InvalidInput {
                            tool: "Edit".to_string(),
                            reason: "missing new_string".to_string(),
                        })?;

                Ok(Some(InputSource::Content(ContentSource::Edit {
                    file_path,
                    old_content,
                    new_content,
                })))
            }
            "apply_patch" => {
                let command =
                    input
                        .tool_input
                        .command
                        .ok_or_else(|| PreToolUseError::InvalidInput {
                            tool: "apply_patch".to_string(),
                            reason: "missing command".to_string(),
                        })?;
                let sources = normalize_apply_patch(&command)?;
                if sources.len() == 1 {
                    Ok(Some(InputSource::Content(
                        sources.into_iter().next().expect("one source"),
                    )))
                } else {
                    Ok(Some(InputSource::ContentBatch(sources)))
                }
            }
            _ => {
                // Unknown tool - return None (fail-open)
                Ok(None)
            }
        }
    }

    /// Read command from wrapped-command argv (PATH-wrapper mode)
    ///
    /// Takes the process's argv and returns it as a CommandSource
    pub fn read_from_argv(&self, argv: Vec<String>) -> CommandSource {
        CommandSource::Argv(argv)
    }

    /// Segment a command string into normalized tokens
    ///
    /// This is the core segmentation logic from org-rule-guard.py's check_bash:
    /// - Splits on ;, &&, ||, |, &, newline
    /// - Skips sudo, env assignments, wrapper prefixes
    /// - Expands a `sh -c`-style command-string payload into its own tokens
    /// - Basename-matches executables against tool_keywords
    ///
    /// Returns a list of command tokens. There is one per segment found in
    /// the input, plus the tokens a `sh -c` payload contributes after its
    /// shell token.
    pub fn segment_command(&self, source: &CommandSource) -> Vec<CommandToken> {
        self.segment_command_with_output(source)
            .into_iter()
            .map(|(token, _)| token)
            .collect()
    }

    fn segment_command_with_output(&self, source: &CommandSource) -> Vec<(CommandToken, bool)> {
        let Some(env_assign_pattern) = &self.env_assign_pattern else {
            return vec![];
        };
        let commands = match source {
            CommandSource::Hook(command) => lex_shell_commands_with_output(command),
            // argv metacharacters are data. Only shell -c operands are lexed.
            CommandSource::Argv(argv) => vec![(argv.clone(), false)],
        };
        commands
            .into_iter()
            .filter_map(|(words, contained)| {
                command_token_from_words(words, env_assign_pattern, &self.ignored_prefixes)
                    .map(|token| (token, contained))
            })
            .flat_map(|(token, contained)| {
                expand_shell_payload_tokens_with_output(
                    token,
                    contained,
                    env_assign_pattern,
                    &self.ignored_prefixes,
                    0,
                )
            })
            .collect()
    }

    /// Get all unique executable basenames from a command source
    ///
    /// This is used for pack dispatch: each pack registers tool_keywords
    /// (e.g., ["vault", "bao"]), and we match tokens against those keywords
    pub fn get_executables(&self, source: &CommandSource) -> Vec<String> {
        let mut seen = HashSet::new();
        self.segment_command(source)
            .into_iter()
            .map(|token| token.executable)
            .filter(|executable| seen.insert(executable.clone()))
            .collect()
    }

    /// Load a rule pack into the engine for pack dispatch
    ///
    /// This builds an index from tool_keywords to pack_ids so that when
    /// we evaluate a command, we can quickly find which packs to check.
    pub fn load_pack(&mut self, pack: crate::rule_pack::Pack) -> Result<()> {
        let result = catch_unwind(AssertUnwindSafe(|| self.load_pack_inner(pack)));
        match result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => {
                self.mark_fail_open(&format!("rule pack failure: {error}"));
                Ok(())
            }
            Err(_) => {
                self.mark_fail_open("rule pack loading panicked");
                Ok(())
            }
        }
    }

    fn load_pack_inner(&mut self, pack: crate::rule_pack::Pack) -> Result<()> {
        validate_pack_regexes(&pack)?;
        let pack_id = pack.id.clone();

        // Replacing a pack must also replace its dispatch entries. Otherwise
        // a reload leaves stale IDs in the index and can evaluate a pack that
        // is no longer installed.
        if let Some(previous) = self.packs.get(&pack_id) {
            for keyword in pack_dispatch_keywords(previous) {
                let keyword = executable_basename(&keyword).to_string();
                if let Some(pack_ids) = self.keyword_index.get_mut(&keyword) {
                    pack_ids.retain(|id| id != &pack_id);
                }
            }
        }

        // Index tool_keywords and any data-driven deprecated executable names
        // for fast dispatch. The latter keeps a manifest-only CLI cutover from
        // requiring executable logic changes.
        for keyword in pack_dispatch_keywords(&pack) {
            let keyword = executable_basename(&keyword).to_string();
            self.keyword_index
                .entry(keyword)
                .or_default()
                .push(pack_id.clone());
        }

        // Store the pack itself
        self.packs.insert(pack_id.clone(), pack);

        Ok(())
    }

    /// Load a per-repository override only after proving its scope, trusted
    /// release reference, freshness, and rule IDs against every loaded pack.
    /// A malformed or untrusted override is an error and is never installed.
    pub fn load_verified_override(
        &mut self,
        manifest: &crate::overrides::RepoOverride,
        repository: &str,
        trusted_ref: &str,
    ) -> Result<()> {
        let packs: Vec<crate::rule_pack::Pack> = self.packs.values().cloned().collect();
        crate::overrides::validate_override(manifest, repository, trusted_ref, &packs)?;
        self.exempted_rule_ids = manifest.exempted_rule_ids.iter().cloned().collect();
        Ok(())
    }

    /// Load a verified override from its release artifact.
    pub fn load_verified_override_from_file<P: AsRef<Path>>(
        &mut self,
        path: P,
        repository: &str,
        trusted_ref: &str,
    ) -> Result<()> {
        let packs: Vec<crate::rule_pack::Pack> = self.packs.values().cloned().collect();
        let manifest =
            crate::overrides::load_verified_override(path, repository, trusted_ref, &packs)?;
        self.exempted_rule_ids = manifest.exempted_rule_ids.into_iter().collect();
        Ok(())
    }

    /// Load one rule pack file. Any unreadable, malformed, or otherwise
    /// invalid file leaves this engine in its unconditional fail-open state.
    pub fn load_pack_from_file<P: AsRef<Path>>(&mut self, path: P) -> Result<()> {
        let path = path.as_ref().to_path_buf();
        let result = catch_unwind(AssertUnwindSafe(|| {
            let pack = crate::rule_pack::load_pack(&path)
                .with_context(|| format!("Failed to load rule pack from: {}", path.display()))?;
            self.load_pack(pack)
        }));

        match result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => {
                self.mark_fail_open(&format!("rule pack failure: {error}"));
                Ok(())
            }
            Err(_) => {
                self.mark_fail_open("rule pack loading panicked");
                Ok(())
            }
        }
    }

    /// Load rule packs from a directory
    ///
    /// Reads all .json files from the directory and loads them as packs.
    pub fn load_packs_from_dir<P: AsRef<Path>>(&mut self, dir: P) -> Result<()> {
        let dir = dir.as_ref();
        let result = catch_unwind(AssertUnwindSafe(|| self.load_packs_from_dir_inner(dir)));
        match result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => {
                self.mark_fail_open(&format!("rule pack directory failure: {error}"));
                Ok(())
            }
            Err(_) => {
                self.mark_fail_open("rule pack directory loading panicked");
                Ok(())
            }
        }
    }

    fn load_packs_from_dir_inner(&mut self, dir: &Path) -> Result<()> {
        let entries = std::fs::read_dir(dir)
            .with_context(|| format!("Failed to read pack directory: {}", dir.display()))?;

        for entry in entries {
            let entry = entry.context("Failed to read directory entry")?;
            let path = entry.path();

            // Only load .json files
            if path.extension().and_then(|e| e.to_str()) == Some("json") {
                let pack = crate::rule_pack::load_pack(&path)
                    .with_context(|| format!("Failed to load pack from: {}", path.display()))?;
                self.load_pack(pack)?;
            }
        }

        Ok(())
    }

    /// Evaluate a command token against loaded rule packs
    ///
    /// This is the core pack dispatch logic:
    /// 1. Find packs whose tool_keywords match the token's executable
    /// 2. For each matching pack, check safe_patterns first (skip the rest if any match)
    /// 3. Then check guarded_patterns (return first match)
    /// 4. Return the most severe result (deny > rewrite > warning > allowed)
    pub fn evaluate_token(&self, token: &CommandToken) -> CheckResult {
        match catch_unwind(AssertUnwindSafe(|| self.evaluate_token_inner(token))) {
            Ok(result) => result,
            Err(_) => self.guard_failure_result("token evaluation panicked"),
        }
    }

    fn evaluate_token_inner(&self, token: &CommandToken) -> CheckResult {
        self.evaluate_token_with_output(token, false)
    }

    fn evaluate_token_with_output(&self, token: &CommandToken, contained: bool) -> CheckResult {
        if self.should_fail_open() {
            return if self.should_fail_closed() {
                CheckResult::Denied {
                    reason: "Guard crash in fail-closed mode - rejecting all commands".to_string(),
                    pack_id: "fail-closed".to_string(),
                    pattern_id: "guard-crash".to_string(),
                    matched_path: None,
                }
            } else {
                CheckResult::Allowed
            };
        }

        let executable = &token.executable;

        // Reconstruct the full command string for regex matching
        let full_command = render_command(token);

        // Find packs that match this executable via tool_keywords
        let mut matching_pack_ids = Vec::new();
        if let Some(ids) = self.keyword_index.get(executable) {
            for pack_id in ids {
                if !matching_pack_ids.contains(pack_id) {
                    matching_pack_ids.push(pack_id.clone());
                }
            }
        }

        if matching_pack_ids.is_empty() {
            // No packs match this executable - allow by default (fail-open)
            return CheckResult::Allowed;
        }

        // Check each matching pack
        let mut result = CheckResult::Allowed;

        for pack_id in &matching_pack_ids {
            let pack = match self.packs.get(pack_id) {
                Some(p) => p,
                None => continue, // Pack not loaded - skip
            };

            // Check safe_patterns first - if any match, skip this pack entirely
            let safe_match = pack.safe_patterns.iter().find_map(|pattern| {
                match self.pattern_matches_command_with_output(pattern, &full_command, contained) {
                    Ok(true) => Some(Ok(true)),
                    Ok(false) => None,
                    Err(()) => Some(Err(())),
                }
            });

            if matches!(safe_match, Some(Err(()))) {
                return CheckResult::Allowed;
            }

            if matches!(safe_match, Some(Ok(true))) {
                // Safe pattern matched - this pack doesn't apply
                continue;
            }

            // Check guarded_patterns
            for guarded_pattern in &pack.guarded_patterns {
                if !guarded_pattern.enabled || self.exempted_rule_ids.contains(&guarded_pattern.id)
                {
                    continue;
                }
                // Create a temporary Pattern wrapper for the guarded pattern's check
                let pattern_wrapper = crate::rule_pack::Pattern {
                    id: guarded_pattern.id.clone(),
                    check: guarded_pattern.check.clone(),
                };

                let matches = match self.pattern_matches_command(&pattern_wrapper, &full_command) {
                    Ok(matches) => matches,
                    Err(()) => return CheckResult::Allowed,
                };

                if matches {
                    // Pattern matched - convert to CheckResult
                    let rewrite_source = if guarded_pattern.redirect.rewrite_template.as_deref()
                        == Some("{command_without_force}")
                    {
                        std::iter::once(token.executable.as_str())
                            .chain(token.args.iter().map(String::as_str))
                            .map(quote_shell_word)
                            .collect::<Vec<_>>()
                            .join(" ")
                    } else {
                        full_command.clone()
                    };
                    let pattern_result =
                        self.guarded_pattern_to_result(guarded_pattern, pack_id, &rewrite_source);

                    // Return immediately if this is a deny (most severe)
                    if matches!(pattern_result, CheckResult::Denied { .. }) {
                        return pattern_result;
                    }

                    // Otherwise, track the most severe result so far
                    result = self.most_severe_result(result, pattern_result);
                }
            }
        }

        result
    }

    /// Evaluate unconditional packs against the entire raw command string
    ///
    /// This handles packs with empty tool_keywords (like secrets) that scan the
    /// whole command regardless of which executable is invoked. This catches
    /// cases like `echo "ghp_..." >> file` where the dangerous pattern has no
    /// guarded executable to basename-match.
    ///
    /// Returns early on the first deny, otherwise returns the most severe result.
    fn evaluate_unconditional_packs(&self, full_command: &str) -> CheckResult {
        let mut result = CheckResult::Allowed;

        for (pack_id, pack) in &self.packs {
            // Skip packs that have tool_keywords (they use basename dispatch)
            if !pack.tool_keywords.is_empty() {
                continue;
            }

            // Check safe_patterns first - if any match, skip this pack entirely
            let safe_match = pack.safe_patterns.iter().find_map(|pattern| {
                match self.pattern_matches_command(pattern, full_command) {
                    Ok(true) => Some(Ok(true)),
                    Ok(false) => None,
                    Err(()) => Some(Err(())),
                }
            });

            if matches!(safe_match, Some(Err(()))) {
                return CheckResult::Allowed;
            }

            if matches!(safe_match, Some(Ok(true))) {
                // Safe pattern matched - this pack doesn't apply
                continue;
            }

            // Check guarded_patterns
            for guarded_pattern in &pack.guarded_patterns {
                if !guarded_pattern.enabled || self.exempted_rule_ids.contains(&guarded_pattern.id)
                {
                    continue;
                }
                // Create a temporary Pattern wrapper for the guarded pattern's check
                let pattern_wrapper = crate::rule_pack::Pattern {
                    id: guarded_pattern.id.clone(),
                    check: guarded_pattern.check.clone(),
                };

                let matches = match self.pattern_matches_command(&pattern_wrapper, full_command) {
                    Ok(matches) => matches,
                    Err(()) => return CheckResult::Allowed,
                };

                if matches {
                    // Pattern matched - convert to CheckResult
                    let pattern_result =
                        self.guarded_pattern_to_result(guarded_pattern, pack_id, full_command);

                    // Return immediately if this is a deny (most severe)
                    if matches!(pattern_result, CheckResult::Denied { .. }) {
                        return pattern_result;
                    }

                    // Otherwise, track the most severe result so far
                    result = self.most_severe_result(result, pattern_result);
                }
            }
        }

        result
    }

    /// Evaluate all command tokens and return the most severe result
    ///
    /// This is the main entry point for command-mode checking:
    /// - Segments the command into tokens
    /// - Evaluates each token against loaded packs
    /// - Returns the most severe result across all tokens
    /// - Records telemetry result if telemetry store is configured
    pub fn evaluate_command(&self, source: &CommandSource) -> CheckResult {
        let result = match catch_unwind(AssertUnwindSafe(|| self.evaluate_command_inner(source))) {
            Ok(result) => result,
            Err(_) => self.guard_failure_result("command evaluation panicked"),
        };

        // Record telemetry result if configured
        self.record_telemetry_result(&result);

        result
    }

    /// Render a deterministic explanation of command dispatch and pattern
    /// evaluation for the human-facing `check --debug` command.
    ///
    /// This deliberately reuses the same tokenization and pattern matcher as
    /// normal evaluation. It is diagnostic output only: callers still use
    /// [`evaluate_command`] for the authoritative result.
    pub fn debug_command_trace(&self, source: &CommandSource, result: &CheckResult) -> String {
        use std::collections::BTreeSet;
        use std::fmt::Write as _;

        let full_command = match source {
            CommandSource::Hook(command) => command.clone(),
            CommandSource::Argv(argv) => argv.join(" "),
        };
        let mut dispatched = BTreeSet::new();

        for (pack_id, pack) in &self.packs {
            if pack.tool_keywords.is_empty() {
                dispatched.insert((pack_id.clone(), full_command.clone(), false));
            }
        }

        for (token, contained) in self.segment_command_with_output(source) {
            let command = render_command(&token);
            if let Some(pack_ids) = self.keyword_index.get(&token.executable) {
                for pack_id in pack_ids {
                    dispatched.insert((pack_id.clone(), command.clone(), contained));
                }
            }
        }

        let mut trace = String::from("DEBUG: Pattern matching trace\n");
        let _ = writeln!(trace, "Command: {full_command}");

        if dispatched.is_empty() {
            trace.push_str("Pack dispatched: none\n");
        }

        for (pack_id, command, contained) in dispatched {
            let Some(pack) = self.packs.get(&pack_id) else {
                continue;
            };

            let _ = writeln!(trace, "Pack dispatched: {pack_id} (input: {command})");
            trace.push_str("Safe patterns checked:\n");
            if pack.safe_patterns.is_empty() {
                trace.push_str("  (none)\n");
            }
            for pattern in &pack.safe_patterns {
                let matched = self
                    .pattern_matches_command_with_output(pattern, &command, contained)
                    .unwrap_or(false);
                let status = if matched { "MATCH" } else { "NO MATCH" };
                let _ = writeln!(
                    trace,
                    "  {}: {status} (check: {})",
                    pattern.id,
                    debug_check_description(&pattern.check)
                );
            }

            trace.push_str("Guarded patterns checked:\n");
            if pack.guarded_patterns.is_empty() {
                trace.push_str("  (none)\n");
            }
            for pattern in &pack.guarded_patterns {
                if !pattern.enabled {
                    let _ = writeln!(trace, "  {}: SKIPPED (disabled)", pattern.id);
                    continue;
                }
                if self.exempted_rule_ids.contains(&pattern.id) {
                    let _ = writeln!(trace, "  {}: SKIPPED (verified override)", pattern.id);
                    continue;
                }

                let wrapper = crate::rule_pack::Pattern {
                    id: pattern.id.clone(),
                    check: pattern.check.clone(),
                };
                let matched = self
                    .pattern_matches_command(&wrapper, &command)
                    .unwrap_or(false);
                let status = if matched { "MATCH" } else { "NO MATCH" };
                let _ = writeln!(
                    trace,
                    "  {}: {status} (check: {})",
                    pattern.id,
                    debug_check_description(&pattern.check)
                );
            }
        }

        match result {
            CheckResult::Denied {
                pack_id,
                pattern_id,
                ..
            } => {
                let _ = writeln!(trace, "Final verdict: DENY ({pack_id}/{pattern_id})");
            }
            CheckResult::Rewrite {
                pack_id,
                pattern_id,
                ..
            } => {
                let _ = writeln!(trace, "Final verdict: REWRITE ({pack_id}/{pattern_id})");
            }
            CheckResult::Warning {
                pack_id,
                pattern_id,
                ..
            } => {
                let _ = writeln!(trace, "Final verdict: WARNING ({pack_id}/{pattern_id})");
            }
            CheckResult::Allowed => trace.push_str("Final verdict: ALLOW\n"),
        }

        trace
    }

    fn evaluate_command_inner(&self, source: &CommandSource) -> CheckResult {
        if self.should_fail_open() {
            return if self.should_fail_closed() {
                CheckResult::Denied {
                    reason: "Guard crash in fail-closed mode - rejecting all commands".to_string(),
                    pack_id: "fail-closed".to_string(),
                    pattern_id: "guard-crash".to_string(),
                    matched_path: None,
                }
            } else {
                CheckResult::Allowed
            };
        }

        // First, evaluate unconditional packs (those with empty tool_keywords) only for
        // hook input. This is the secrets path: it scans the complete raw Bash command
        // regardless of executable, catching `echo "ghp_..." >> file` where no guarded
        // executable exists to basename-match. A PATH wrapper sees only argv for binaries
        // it shadows, so it cannot provide this command-wide guarantee.
        let unconditional_result = match source {
            CommandSource::Hook(command) => self.evaluate_unconditional_packs(command),
            CommandSource::Argv(_) => CheckResult::Allowed,
        };
        if matches!(unconditional_result, CheckResult::Denied { .. }) {
            return unconditional_result;
        }

        // Then proceed with token-based evaluation for basename-dispatched packs
        let tokens = self.segment_command_with_output(source);

        if tokens.is_empty() {
            return unconditional_result;
        }

        let mut result = unconditional_result;

        for (token, contained) in &tokens {
            let token_result = self.evaluate_token_with_output(token, *contained);
            result = self.most_severe_result(result, token_result);

            // Early exit on deny
            if matches!(result, CheckResult::Denied { .. }) {
                return result;
            }
        }

        if let CheckResult::Rewrite {
            reason,
            pack_id,
            pattern_id,
            ..
        } = &result
        {
            let force_template = self
                .packs
                .get(pack_id)
                .and_then(|pack| {
                    pack.guarded_patterns
                        .iter()
                        .find(|pattern| &pattern.id == pattern_id)
                })
                .and_then(|pattern| pattern.redirect.rewrite_template.as_deref())
                == Some("{command_without_force}");
            if force_template {
                let command = match source {
                    CommandSource::Hook(command) => command.clone(),
                    CommandSource::Argv(argv) => argv
                        .iter()
                        .map(|word| quote_shell_word(word))
                        .collect::<Vec<_>>()
                        .join(" "),
                };
                return match self.strip_git_force_flags(&command) {
                    Some(rewrite) => CheckResult::Rewrite { reason: reason.clone(), rewrite, pack_id: pack_id.clone(), pattern_id: pattern_id.clone() },
                    None => CheckResult::Denied {
                        reason: "Cannot prove a force-push rewrite preserves this shell command. Remove --force/-f/--force-with-lease from the git push options yourself, preserving its working directory, wrappers, quotes and other commands, then retry.".to_string(),
                        pack_id: pack_id.clone(), pattern_id: pattern_id.clone(), matched_path: None,
                    },
                };
            }
        }
        result
    }

    fn pattern_matches_command_with_output(
        &self,
        pattern: &crate::rule_pack::Pattern,
        command: &str,
        contained: bool,
    ) -> std::result::Result<bool, ()> {
        if matches!(&pattern.check, crate::rule_pack::Check::Predicate { predicate_name, .. }
            if predicate_name == "git_credential_stdout_redirected")
        {
            return Ok(contained
                && command
                    .split_whitespace()
                    .take(3)
                    .eq(["git", "credential", "fill"]));
        }
        self.pattern_matches_command(pattern, command)
    }

    /// Check if a pattern matches a command string
    fn pattern_matches_command(
        &self,
        pattern: &crate::rule_pack::Pattern,
        command: &str,
    ) -> std::result::Result<bool, ()> {
        match &pattern.check {
            crate::rule_pack::Check::CommandRegex { regex } => {
                // Compile and match the regex
                match Regex::new(regex) {
                    Ok(re) => Ok(re.is_match(command)),
                    Err(_) => {
                        // An invalid pattern invalidates the check, rather than
                        // merely becoming a non-match that lets another pattern deny.
                        report_fail_open(&format!("invalid regex in pattern '{}'", pattern.id));
                        Err(())
                    }
                }
            }
            crate::rule_pack::Check::ContentRegex { .. } => {
                // Content regex doesn't apply to command-mode checks
                Ok(false)
            }
            crate::rule_pack::Check::Predicate {
                predicate_name,
                data,
            } => {
                // Evaluate state-aware predicates for Tier 2 rules and
                // data-driven predicates whose policy lives in the pack.
                match self.evaluate_command_predicate(predicate_name, data.as_ref(), command) {
                    Ok(result) => Ok(result),
                    Err(_) => {
                        // Predicate evaluation error - fail open
                        report_fail_open(&format!(
                            "predicate evaluation failed for '{}'",
                            predicate_name
                        ));
                        Err(())
                    }
                }
            }
        }
    }

    /// Evaluate a command-mode predicate against the current state
    fn evaluate_command_predicate(
        &self,
        predicate_name: &str,
        data: Option<&serde_json::Value>,
        command: &str,
    ) -> Result<bool> {
        match predicate_name {
            "deprecated_command" => self.matches_deprecated_command(data, command),
            "requires_flush_first" => {
                // Tier 2: Deny unless flush has already occurred in this session
                // Returns true (pattern matches/deny) when flush has NOT occurred
                if let Some(state_store) = &self.state_store {
                    Ok(!state_store.has_flush()?)
                } else {
                    // No state store available - fail open (allow the command)
                    Ok(false)
                }
            }
            "requires_pull_first" => {
                // Tier 2: Deny unless git pull has already occurred in this session
                // Returns true (pattern matches/deny) when pull has NOT occurred
                if let Some(state_store) = &self.state_store {
                    Ok(!state_store.has_git_pull()?)
                } else {
                    // No state store available - fail open
                    Ok(false)
                }
            }
            "repair_requires_flush" => {
                // Tier 2: Deny bead/bf doctor --repair unless flush has already occurred this session
                // Returns true (pattern matches/deny) when:
                // 1. The command is a repair operation, AND
                // 2. Flush has NOT occurred in this session
                if let Some(state_store) = &self.state_store {
                    let is_repair = command.contains("doctor") && command.contains("repair");
                    let flush_has_occurred = state_store.has_flush()?;
                    // Deny only if this is a repair command AND flush hasn't happened
                    Ok(is_repair && !flush_has_occurred)
                } else {
                    // No state store available - fail open (allow the command)
                    Ok(false)
                }
            }
            "flush_requires_pull" => {
                // Tier 2: Deny bead/bf sync flush-only unless git pull has already occurred this session
                // Returns true (pattern matches/deny) when:
                // 1. The command is a flush operation (bead/bf sync flush-only), AND
                // 2. Git pull has NOT occurred in this session
                if let Some(state_store) = &self.state_store {
                    let is_flush = command.contains("sync") && command.contains("flush-only");
                    let pull_has_occurred = state_store.has_git_pull()?;
                    // Deny only if this is a flush command AND pull hasn't happened
                    Ok(is_flush && !pull_has_occurred)
                } else {
                    // No state store available - fail open (allow the command)
                    Ok(false)
                }
            }
            "push_requires_current_remote_head" => {
                // Tier 2: Deny git push when local tracked remote HEAD doesn't match actual remote HEAD
                // Returns true (pattern matches/deny) when:
                // 1. The command is a git push (without --force, handled separately), AND
                // 2. Remote HEAD has moved forward since last fetch/pull
                // This is a deliberate exception to no-I/O-in-hot-path: git push is already a network operation
                let is_push = command.contains("git push") && !command.contains("--force");
                if !is_push {
                    return Ok(false);
                }

                // Perform live remote HEAD check
                match check_remote_head_stale() {
                    Ok(is_stale) => Ok(is_stale),
                    Err(_) => {
                        // Check failed (not in a git repo, network error, etc.) - fail open
                        Ok(false)
                    }
                }
            }
            _ => {
                // Unknown predicate - fail open (allow the command)
                Ok(false)
            }
        }
    }

    /// Match a command against the deprecated executable names supplied by a
    /// rule pack. The canonical name is data too: it is explicitly allowed,
    /// while the predicate never rewrites one CLI's syntax into another's.
    fn matches_deprecated_command(
        &self,
        data: Option<&serde_json::Value>,
        command: &str,
    ) -> Result<bool> {
        let data = data.context("deprecated_command predicate is missing data")?;
        let object = data
            .as_object()
            .context("deprecated_command predicate data must be an object")?;
        let canonical = object
            .get("currently_canonical")
            .or_else(|| object.get("canonical"))
            .and_then(serde_json::Value::as_str)
            .filter(|name| !name.is_empty())
            .context("deprecated_command data needs a canonical name")?;
        let deprecated = object
            .get("deprecated")
            .and_then(serde_json::Value::as_array)
            .context("deprecated_command data needs a deprecated-name list")?;
        let deprecated: Vec<&str> = deprecated
            .iter()
            .map(|name| {
                name.as_str()
                    .filter(|name| !name.is_empty())
                    .context("deprecated_command data contains an invalid name")
            })
            .collect::<Result<_>>()?;

        let Some(env_assign_pattern) = &self.env_assign_pattern else {
            return Ok(false);
        };

        Ok(lex_shell_commands(command)
            .into_iter()
            .filter_map(|words| {
                command_token_from_words(words, env_assign_pattern, &self.ignored_prefixes)
            })
            .any(|token| {
                token.executable != canonical && deprecated.contains(&token.executable.as_str())
            }))
    }

    /// Convert a GuardedPattern to a CheckResult
    fn guarded_pattern_to_result(
        &self,
        pattern: &crate::rule_pack::GuardedPattern,
        pack_id: &str,
        command: &str,
    ) -> CheckResult {
        match pattern.redirect.channel {
            crate::rule_pack::Channel::Deny => CheckResult::Denied {
                reason: render_reason(&pattern.redirect.reason_template, None, None),
                pack_id: pack_id.to_string(),
                pattern_id: pattern.id.clone(),
                matched_path: None,
            },
            crate::rule_pack::Channel::UpdatedInput => {
                if pattern.redirect.rewrite_template.as_deref() == Some("{command_without_force}")
                    && self.strip_git_force_flags(command).is_none()
                {
                    return CheckResult::Denied {
                        reason: "Cannot prove a force-push rewrite preserves this command. Remove --force/-f/--force-with-lease from the git push options yourself, keeping all other arguments and shell context, then retry.".to_string(),
                        pack_id: pack_id.to_string(), pattern_id: pattern.id.clone(), matched_path: None,
                    };
                }
                let rewrite = self
                    .render_command_rewrite(pattern.redirect.rewrite_template.as_deref(), command);
                CheckResult::Rewrite {
                    reason: render_reason(&pattern.redirect.reason_template, None, None),
                    rewrite,
                    pack_id: pack_id.to_string(),
                    pattern_id: pattern.id.clone(),
                }
            }
            crate::rule_pack::Channel::AdditionalContext => CheckResult::Warning {
                reason: render_reason(&pattern.redirect.reason_template, None, None),
                pack_id: pack_id.to_string(),
                pattern_id: pattern.id.clone(),
            },
        }
    }

    /// Render a command-mode rewrite from a rule pack.
    ///
    /// Most rewrites are literal replacement strings. The force-push rule is
    /// intentionally different: `{command_without_force}` is a small,
    /// explicit transformation that preserves every push argument while
    /// removing only the history-rewriting options. Keeping this in the
    /// command engine lets the hook and PATH-wrapper front-ends share exactly
    /// the same safe argv decision.
    fn render_command_rewrite(&self, template: Option<&str>, command: &str) -> String {
        match template {
            Some("{command_without_force}") => self
                .strip_git_force_flags(command)
                .unwrap_or_else(|| command.to_string()),
            Some(template) => template.to_string(),
            None => command.to_string(),
        }
    }

    fn strip_git_force_flags(&self, command: &str) -> Option<String> {
        let segments = shell_word_spans(command)?;
        let env_assign_pattern = self.env_assign_pattern.as_ref()?;
        let mut removals = Vec::new();
        for words in segments {
            let values: Vec<_> = words.iter().map(|word| word.0.clone()).collect();
            let executable =
                strip_command_prefixes(&values, env_assign_pattern, &self.ignored_prefixes);
            if values
                .get(executable)
                .is_some_and(|word| SHELL_PAYLOAD_BASENAMES.contains(&executable_basename(word)))
            {
                return None;
            }
            if values.get(executable).map(|word| executable_basename(word)) != Some("git")
                || values.get(executable + 1).map(String::as_str) != Some("push")
            {
                continue;
            }
            let mut index = executable + 2;
            while index < words.len() {
                let arg = values[index].as_str();
                if arg == "--" {
                    break;
                }
                if matches!(arg, "--force" | "-f" | "--force-with-lease")
                    || arg.starts_with("--force-with-lease=")
                {
                    let (_, start, mut end) = words[index];
                    // Consume one adjacent blank, leaving all other source
                    // bytes (including quotes and shell operators) untouched.
                    if command.as_bytes().get(end) == Some(&b' ') {
                        end += 1;
                    }
                    removals.push((start, end));
                } else if matches!(
                    arg,
                    "-o" | "--push-option"
                        | "--repo"
                        | "--receive-pack"
                        | "--exec"
                        | "--recurse-submodules"
                ) {
                    index += 1;
                    if index >= words.len() {
                        return None;
                    }
                } else if arg.starts_with('-') && !known_push_option(arg) {
                    // Unknown options may consume the next word. Never guess
                    // that a force-looking operand is a real force flag.
                    return None;
                }
                index += 1;
            }
        }
        if removals.is_empty() {
            return None;
        }
        let mut rewrite = command.to_string();
        for (start, end) in removals.into_iter().rev() {
            rewrite.replace_range(start..end, "");
        }
        Some(rewrite)
    }

    /// Determine the most severe of two check results
    ///
    /// Severity order: Deny > Rewrite > Warning > Allowed
    fn most_severe_result(&self, a: CheckResult, b: CheckResult) -> CheckResult {
        match (&a, &b) {
            (CheckResult::Denied { .. }, _) => a,
            (_, CheckResult::Denied { .. }) => b,
            (CheckResult::Rewrite { .. }, CheckResult::Allowed) => a,
            (CheckResult::Allowed, CheckResult::Rewrite { .. }) => b,
            (CheckResult::Rewrite { .. }, _) => a,
            (_, CheckResult::Rewrite { .. }) => b,
            (CheckResult::Warning { .. }, CheckResult::Allowed) => a,
            (CheckResult::Allowed, CheckResult::Warning { .. }) => b,
            _ => a,
        }
    }

    /// Return packs whose `applies_to` selectors match a Write/Edit target.
    ///
    /// The returned references preserve the input pack order and include every
    /// matching pack: a YAML write may be relevant to both the storage-class
    /// and image-tag packs. The same selector dispatch is intentionally used by
    /// the beads pack, whose actual check is a filesystem predicate rather than
    /// a content regex.
    pub fn dispatch_content_packs<'a>(
        &self,
        source: &ContentSource,
        packs: &'a [Pack],
    ) -> Vec<&'a Pack> {
        match catch_unwind(AssertUnwindSafe(|| {
            if self.should_fail_open() {
                return if self.should_fail_closed() {
                    // Return empty pack list - evaluation will deny below
                    Vec::new()
                } else {
                    Vec::new()
                };
            }
            packs
                .iter()
                .filter(|pack| {
                    pack.applies_to.iter().any(|glob| {
                        // Early manifests used the tool name (Write/Edit)
                        // as the content selector. Keep those manifests
                        // loadable while newer packs use file globs.
                        matches!(glob.as_str(), "Write" | "Edit") || source.matches_glob(glob)
                    })
                })
                .collect()
        })) {
            Ok(packs) => packs,
            Err(_) => {
                report_fail_open("content pack dispatch panicked");
                Vec::new()
            }
        }
    }

    /// Evaluate content (Write/Edit operations) against loaded rule packs
    ///
    /// This is the main entry point for content-mode checking:
    /// - Dispatches to packs whose applies_to globs match the file path
    /// - Checks safe_patterns first (skip pack if any match)
    /// - Then checks guarded_patterns (return first match)
    /// - Returns the most severe result across all matching packs
    /// - Records telemetry result if telemetry store is configured
    pub fn evaluate_content(&self, source: &ContentSource) -> CheckResult {
        let result = match catch_unwind(AssertUnwindSafe(|| self.evaluate_content_inner(source))) {
            Ok(result) => result,
            Err(_) => self.guard_failure_result("content evaluation panicked"),
        };

        // Record telemetry result if configured
        self.record_telemetry_result(&result);

        result
    }

    /// Evaluate every file normalized from one multi-file Codex patch and
    /// return the most severe result across the complete patch.
    ///
    pub fn evaluate_content_batch(&self, sources: &[ContentSource]) -> CheckResult {
        let mut result = CheckResult::Allowed;
        for source in sources {
            let file_result =
                match catch_unwind(AssertUnwindSafe(|| self.evaluate_content_inner(source))) {
                    Ok(result) => result,
                    Err(_) => self.guard_failure_result("content batch evaluation panicked"),
                };
            result = self.most_severe_result(result, file_result);
            if matches!(result, CheckResult::Denied { .. }) {
                break;
            }
        }

        // Record telemetry result if configured
        self.record_telemetry_result(&result);

        result
    }

    fn evaluate_content_inner(&self, source: &ContentSource) -> CheckResult {
        if let crate::github_workflows::Detection::Matched {
            matched_path,
            reason,
        } = crate::github_workflows::detect(source.file_path())
        {
            return CheckResult::Denied {
                reason,
                pack_id: crate::github_workflows::PACK_ID.to_string(),
                pattern_id: crate::github_workflows::PATTERN_ID.to_string(),
                matched_path: Some(matched_path),
            };
        }

        // The Job/CronJob guard judges only the content being introduced:
        // `new_content()` is the full Write body, or the Edit's replacement
        // text, so an Edit that *removes* a Job (old text matching, new text
        // clean) stays allowed. The denial carries no `matched_path` -- that
        // slot names a path, and this guard denied on content -- so the
        // rendered reason falls back to `file=<target>` like every other
        // content-pattern denial. The offending line stays on the module's
        // `Detection` seam for in-process consumers.
        if let crate::job_cronjob_yaml::Detection::Matched { reason, .. } =
            crate::job_cronjob_yaml::detect(source.file_path(), source.new_content())
        {
            return CheckResult::Denied {
                reason,
                pack_id: crate::job_cronjob_yaml::PACK_ID.to_string(),
                pattern_id: crate::job_cronjob_yaml::PATTERN_ID.to_string(),
                matched_path: None,
            };
        }

        if self.should_fail_open() {
            return if self.should_fail_closed() {
                CheckResult::Denied {
                    reason: "Guard crash in fail-closed mode - rejecting all operations"
                        .to_string(),
                    pack_id: "fail-closed".to_string(),
                    pattern_id: "guard-crash".to_string(),
                    matched_path: None,
                }
            } else {
                CheckResult::Allowed
            };
        }

        // Collect all loaded packs for dispatch
        let packs_slice: &[Pack] = &self.packs.values().cloned().collect::<Vec<_>>();

        // Find packs whose applies_to selectors match this file
        let matching_packs = self.dispatch_content_packs(source, packs_slice);

        if matching_packs.is_empty() {
            // No packs match this file type - allow by default (fail-open)
            return CheckResult::Allowed;
        }

        // Check each matching pack
        let mut result = CheckResult::Allowed;

        for pack in matching_packs {
            // Check safe_patterns first - if any match, skip this pack entirely
            let safe_match = pack.safe_patterns.iter().find_map(|pattern| {
                match self.pattern_matches_content(pattern, source) {
                    Ok(true) => Some(Ok(true)),
                    Ok(false) => None,
                    Err(()) => Some(Err(())),
                }
            });

            if matches!(safe_match, Some(Err(()))) {
                return CheckResult::Allowed;
            }

            if matches!(safe_match, Some(Ok(true))) {
                // Safe pattern matched - this pack doesn't apply
                continue;
            }

            // Check guarded_patterns
            for guarded_pattern in &pack.guarded_patterns {
                if !guarded_pattern.enabled || self.exempted_rule_ids.contains(&guarded_pattern.id)
                {
                    continue;
                }
                // Create a temporary Pattern wrapper for the guarded pattern's check
                let pattern_wrapper = crate::rule_pack::Pattern {
                    id: guarded_pattern.id.clone(),
                    check: guarded_pattern.check.clone(),
                };

                let matches = match self.pattern_matches_content(&pattern_wrapper, source) {
                    Ok(matches) => matches,
                    Err(()) => return CheckResult::Allowed,
                };

                if matches {
                    // Pattern matched - convert to CheckResult
                    let pattern_result =
                        self.guarded_pattern_to_result_content(guarded_pattern, &pack.id, source);

                    // Return immediately if this is a deny (most severe)
                    if matches!(pattern_result, CheckResult::Denied { .. }) {
                        return pattern_result;
                    }

                    // Otherwise, track the most severe result so far
                    result = self.most_severe_result(result, pattern_result);
                }
            }
        }

        result
    }

    /// Check if a pattern matches content (for Write/Edit operations)
    fn pattern_matches_content(
        &self,
        pattern: &crate::rule_pack::Pattern,
        source: &ContentSource,
    ) -> std::result::Result<bool, ()> {
        match &pattern.check {
            crate::rule_pack::Check::ContentRegex { regex } => {
                // Compile and match the regex against the new content
                match Regex::new(regex) {
                    Ok(re) => {
                        let content_to_check = source.new_content();
                        Ok(re.is_match(content_to_check))
                    }
                    Err(_) => {
                        // An invalid pattern invalidates the check
                        report_fail_open(&format!("invalid regex in pattern '{}'", pattern.id));
                        Err(())
                    }
                }
            }
            crate::rule_pack::Check::CommandRegex { .. } => {
                // Command regex doesn't apply to content-mode checks
                Ok(false)
            }
            crate::rule_pack::Check::Predicate { predicate_name, .. } => {
                // Predicates are evaluated against the target path rather
                // than the text being written. The beads pack's
                // `is_shared_checkout` predicate is additionally scoped by
                // `applies_to` during pack dispatch.
                Ok(predicate_name == "is_shared_checkout"
                    && is_shared_beads_target(source.file_path()))
            }
        }
    }

    /// Convert a GuardedPattern to a CheckResult for content-mode
    fn guarded_pattern_to_result_content(
        &self,
        pattern: &crate::rule_pack::GuardedPattern,
        pack_id: &str,
        source: &ContentSource,
    ) -> CheckResult {
        let reason = render_reason(
            &pattern.redirect.reason_template,
            Some(source.new_content()),
            Some(source.file_path()),
        );

        match pattern.redirect.channel {
            crate::rule_pack::Channel::Deny => CheckResult::Denied {
                reason,
                pack_id: pack_id.to_string(),
                pattern_id: pattern.id.clone(),
                matched_path: None,
            },
            crate::rule_pack::Channel::UpdatedInput => {
                let rewrite = pattern
                    .redirect
                    .rewrite_template
                    .clone()
                    .unwrap_or_else(|| source.new_content().to_string());
                CheckResult::Rewrite {
                    reason,
                    rewrite,
                    pack_id: pack_id.to_string(),
                    pattern_id: pattern.id.clone(),
                }
            }
            crate::rule_pack::Channel::AdditionalContext => CheckResult::Warning {
                reason,
                pack_id: pack_id.to_string(),
                pattern_id: pattern.id.clone(),
            },
        }
    }

    /// Record a telemetry evaluation result if telemetry store is configured
    fn record_telemetry_result(&self, result: &CheckResult) {
        let verdict = result.to_verdict();

        if let Some(telemetry_store) = &self.telemetry_store {
            let release_ref = self.release_ref().map(String::from);
            let session_id = self.session_id().map(String::from);
            let harness = self.harness.map(crate::adapter::HarnessId::as_slug);

            let (pack_id, pattern_id) = match result {
                CheckResult::Denied {
                    pack_id,
                    pattern_id,
                    ..
                }
                | CheckResult::Rewrite {
                    pack_id,
                    pattern_id,
                    ..
                }
                | CheckResult::Warning {
                    pack_id,
                    pattern_id,
                    ..
                } => (Some(pack_id.as_str()), Some(pattern_id.as_str())),
                CheckResult::Allowed => (None, None),
            };

            if let Ok(mut store) = telemetry_store.lock() {
                store.record_evaluation_for_rule(
                    verdict,
                    release_ref,
                    session_id,
                    harness,
                    pack_id,
                    pattern_id,
                );
            }
        }

        // Release health is durable state, not just the in-process rolling
        // evaluation window above. Keep this best-effort so a telemetry
        // filesystem problem never changes the guard's allow/deny decision.
        if let (Some(state_store), Some(release_ref)) =
            (&self.state_store, self.release_ref.as_deref())
        {
            if release_ref != "unknown" {
                let _ = state_store.record_release_evaluation(release_ref, verdict.is_deny());
            }
        }
    }

    fn guard_failure_result(&self, message: &str) -> CheckResult {
        report_failure(self.fail_closed, message);
        if self.fail_closed {
            CheckResult::Denied {
                reason: "Guard crash in fail-closed mode - rejecting all operations".to_string(),
                pack_id: "fail-closed".to_string(),
                pattern_id: "guard-crash".to_string(),
                matched_path: None,
            }
        } else {
            CheckResult::Allowed
        }
    }
}

fn debug_check_description(check: &crate::rule_pack::Check) -> String {
    match check {
        crate::rule_pack::Check::CommandRegex { regex } => {
            format!("command regex {regex:?}")
        }
        crate::rule_pack::Check::ContentRegex { regex } => {
            format!("content regex {regex:?}")
        }
        crate::rule_pack::Check::Predicate { predicate_name, .. } => {
            format!("predicate {predicate_name:?}")
        }
    }
}

/// Return every executable name that can cause a pack to be evaluated.
///
/// Most packs declare these names in `tool_keywords`. A data-driven
/// deprecated-command predicate additionally contributes the deprecated names
/// from its manifest data, so changing that list is sufficient to retarget the
/// rule at a future CLI cutover.
fn pack_dispatch_keywords(pack: &Pack) -> Vec<String> {
    let mut keywords = pack.tool_keywords.clone();

    for pattern in &pack.guarded_patterns {
        let crate::rule_pack::Check::Predicate {
            predicate_name,
            data: Some(data),
        } = &pattern.check
        else {
            continue;
        };

        if predicate_name != "deprecated_command" {
            continue;
        }

        let Some(deprecated) = data
            .as_object()
            .and_then(|object| object.get("deprecated"))
            .and_then(serde_json::Value::as_array)
        else {
            continue;
        };

        keywords.extend(
            deprecated
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned),
        );
    }

    keywords
}

fn validate_pack_regexes(pack: &Pack) -> Result<()> {
    for pattern in &pack.safe_patterns {
        validate_check_regex(&pattern.check)?;
    }
    for pattern in &pack.guarded_patterns {
        validate_check_regex(&pattern.check)?;
    }
    Ok(())
}

fn validate_check_regex(check: &crate::rule_pack::Check) -> Result<()> {
    let regex = match check {
        crate::rule_pack::Check::CommandRegex { regex }
        | crate::rule_pack::Check::ContentRegex { regex } => Some(regex),
        crate::rule_pack::Check::Predicate { .. } => None,
    };

    if let Some(regex) = regex {
        Regex::new(regex).context("invalid regex in rule pack")?;
    }
    Ok(())
}

fn report_failure(fail_closed: bool, message: &str) {
    use std::io::Write;
    let mode = if fail_closed {
        "fail-closed"
    } else {
        "fail-open"
    };
    let action = if fail_closed {
        "denying all commands"
    } else {
        "allowing all commands"
    };
    let _ = writeln!(std::io::stderr(), "Engine: {mode}: {message} ({action})");
}

/// Report a fail-open event where the guard crashed and is allowing operations
fn report_fail_open(message: &str) {
    use std::io::Write;
    let _ = writeln!(
        std::io::stderr(),
        "Engine: fail-open: {message} (allowing all commands)"
    );
}

/// Check if the remote HEAD has moved forward since the last fetch/pull.
///
/// This performs a live check against the remote repository to determine if
/// the local checkout's tracked remote HEAD matches the actual current remote HEAD.
///
/// Returns true if the remote HEAD has moved forward (stale), false if up-to-date.
/// Returns an error if the check cannot be performed (not in a git repo, network error, etc.).
pub fn check_remote_head_stale() -> Result<bool> {
    use std::process::Command;

    // Get the current branch's upstream (remote tracking) branch
    let upstream = Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"])
        .output()
        .context("Failed to get upstream branch")?;

    if !upstream.status.success() {
        // No upstream branch configured or not in a git repo
        return Ok(false);
    }

    let upstream = String::from_utf8(upstream.stdout)
        .context("Failed to parse upstream branch output")?
        .trim()
        .to_string();

    if upstream.is_empty() || upstream.contains("@{u}") {
        // No upstream configured or git rev-parse failed
        return Ok(false);
    }

    // Get the local tracked remote HEAD SHA
    let local_head = Command::new("git")
        .args(["rev-parse", &upstream])
        .output()
        .context("Failed to get local remote HEAD")?;

    if !local_head.status.success() {
        // Failed to get local HEAD - fail open
        return Ok(false);
    }

    let local_head = String::from_utf8(local_head.stdout)
        .context("Failed to parse local HEAD output")?
        .trim()
        .to_string();

    if local_head.is_empty() {
        // Empty local HEAD - fail open
        return Ok(false);
    }

    // Parse the upstream to get remote name and branch reference
    // Format is typically "origin/main" or "remote/branch"
    let parts: Vec<&str> = upstream.split('/').collect();
    if parts.len() < 2 {
        // Invalid upstream format - fail open
        return Ok(false);
    }

    let remote_name = parts[0];
    let branch_ref = if parts.len() == 2 {
        format!("refs/heads/{}", parts[1])
    } else {
        format!("refs/heads/{}", parts[1..].join("/"))
    };

    // Get the actual remote HEAD SHA via ls-remote (live check)
    let remote_head = Command::new("git")
        .args(["ls-remote", "--heads", remote_name, &parts[1..].join("/")])
        .output()
        .context("Failed to fetch remote HEAD")?;

    if !remote_head.status.success() {
        // Network error or other issue - fail open
        return Ok(false);
    }

    let output =
        String::from_utf8(remote_head.stdout).context("Failed to parse remote HEAD output")?;

    // Parse the ls-remote output: format is "<SHA>\t<ref>"
    let lines: Vec<&str> = output.lines().collect();
    if lines.is_empty() {
        // No matching remote branch - fail open
        return Ok(false);
    }

    for line in lines {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 2 {
            let remote_sha = parts[0].trim();
            let remote_ref = parts[1].trim();

            if remote_ref == branch_ref
                || remote_ref.ends_with(&format!("/{}", parts[1..].join("/")))
            {
                // Compare SHAs - if they differ, remote has moved forward
                return Ok(remote_sha != local_head);
            }
        }
    }

    // No matching ref found - fail open
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_engine() -> Engine {
        Engine::new()
    }

    // Content-mode tests

    #[test]
    fn test_content_source_write_file_path() {
        let source = ContentSource::Write {
            file_path: "/path/to/file.yaml".to_string(),
            content: "some content".to_string(),
        };
        assert_eq!(source.file_path(), "/path/to/file.yaml");
    }

    #[test]
    fn test_content_source_edit_file_path() {
        let source = ContentSource::Edit {
            file_path: "/path/to/file.yaml".to_string(),
            old_content: "old".to_string(),
            new_content: "new".to_string(),
        };
        assert_eq!(source.file_path(), "/path/to/file.yaml");
    }

    #[test]
    fn test_content_source_write_new_content() {
        let source = ContentSource::Write {
            file_path: "/path/to/file.yaml".to_string(),
            content: "new content".to_string(),
        };
        assert_eq!(source.new_content(), "new content");
    }

    #[test]
    fn test_content_source_edit_new_content() {
        let source = ContentSource::Edit {
            file_path: "/path/to/file.yaml".to_string(),
            old_content: "old content".to_string(),
            new_content: "new content".to_string(),
        };
        assert_eq!(source.new_content(), "new content");
    }

    #[test]
    fn test_content_source_write_content_to_check() {
        let source = ContentSource::Write {
            file_path: "/path/to/file.yaml".to_string(),
            content: "full content".to_string(),
        };
        let to_check = source.content_to_check();
        assert_eq!(to_check.len(), 1);
        assert_eq!(to_check[0], "full content");
    }

    #[test]
    fn test_content_source_edit_content_to_check() {
        let source = ContentSource::Edit {
            file_path: "/path/to/file.yaml".to_string(),
            old_content: "old content".to_string(),
            new_content: "new content".to_string(),
        };
        let to_check = source.content_to_check();
        assert_eq!(to_check.len(), 2);
        assert_eq!(to_check[0], "old content");
        assert_eq!(to_check[1], "new content");
    }

    #[test]
    fn test_matches_glob_yaml_extension() {
        let source = ContentSource::Write {
            file_path: "/path/to/file.yaml".to_string(),
            content: "content".to_string(),
        };
        assert!(source.matches_glob("*.yaml"));
        // .yaml should NOT match *.yml (different extension)
        assert!(!source.matches_glob("*.yml"));
        assert!(!source.matches_glob("*.md"));
    }

    #[test]
    fn test_matches_glob_yml_extension() {
        let source = ContentSource::Edit {
            file_path: "/path/to/file.yml".to_string(),
            old_content: "old".to_string(),
            new_content: "new".to_string(),
        };
        assert!(source.matches_glob("*.yml"));
        assert!(!source.matches_glob("*.yaml"));
    }

    #[test]
    fn test_matches_glob_is_basename_aware() {
        let source = ContentSource::Write {
            file_path: "/repo/manifests/service.yaml".to_string(),
            content: "content".to_string(),
        };

        assert!(source.matches_glob("*.yaml"));
        assert!(source.matches_glob("manifests/*.yaml"));
        assert!(source.matches_glob("**/*.yaml"));
        assert!(!source.matches_glob("manifests/*.yml"));
    }

    #[test]
    fn test_matches_glob_scopes_beads_to_a_path_component() {
        let source = ContentSource::Write {
            file_path: "/repo/.beads/checkpoint/current.json".to_string(),
            content: "content".to_string(),
        };
        let unrelated = ContentSource::Write {
            file_path: "/repo/.beads-old/checkpoint/current.json".to_string(),
            content: "content".to_string(),
        };

        assert!(source.matches_glob(".beads/**"));
        assert!(source.matches_glob(".beads/"));
        assert!(!unrelated.matches_glob(".beads/**"));
    }

    fn test_pack(id: &str, applies_to: &[&str]) -> Pack {
        Pack {
            id: id.to_string(),
            tool_keywords: Vec::new(),
            applies_to: applies_to.iter().map(|glob| (*glob).to_string()).collect(),
            safe_patterns: Vec::new(),
            guarded_patterns: Vec::new(),
        }
    }

    fn beads_pack() -> Pack {
        Pack {
            id: "beads".to_string(),
            tool_keywords: Vec::new(),
            applies_to: vec![".beads/**".to_string()],
            safe_patterns: Vec::new(),
            guarded_patterns: vec![crate::rule_pack::GuardedPattern {
                id: "beads-shared-checkout-write".to_string(),
                enabled: true,
                check: crate::rule_pack::Check::Predicate {
                    predicate_name: "is_shared_checkout".to_string(),
                    data: None,
                },
                tier: crate::rule_pack::Tier::Tier1,
                severity: crate::rule_pack::Severity::Critical,
                explanation: "Writing to .beads/ in a shared checkout risks concurrent corruption"
                    .to_string(),
                redirect: crate::rule_pack::Redirect {
                    channel: crate::rule_pack::Channel::Deny,
                    reason_template: "Use a worktree instead".to_string(),
                    rewrite_template: None,
                },
                destructive: true,
            }],
        }
    }

    #[test]
    fn test_dispatch_content_packs_returns_all_matching_packs_in_order() {
        let engine = default_engine();
        let source = ContentSource::Write {
            file_path: "/repo/manifests/service.yaml".to_string(),
            content: "content".to_string(),
        };
        let packs = vec![
            test_pack("storage-class", &["*.yaml", "*.yml"]),
            test_pack("image-tag", &["*.yaml", "*.yml"]),
            test_pack("markdown", &["*.md"]),
            test_pack("command-only", &[]),
        ];

        let matching = engine.dispatch_content_packs(&source, &packs);

        assert_eq!(
            matching
                .iter()
                .map(|pack| pack.id.as_str())
                .collect::<Vec<_>>(),
            vec!["storage-class", "image-tag"]
        );
    }

    #[test]
    fn test_dispatch_content_packs_also_routes_beads_selector() {
        let engine = default_engine();
        let source = ContentSource::Edit {
            file_path: "/repo/.beads/events.jsonl".to_string(),
            old_content: "old".to_string(),
            new_content: "new".to_string(),
        };
        let packs = vec![
            test_pack("storage-class", &["*.yaml", "*.yml"]),
            test_pack("beads", &[".beads/**"]),
        ];

        let matching = engine.dispatch_content_packs(&source, &packs);

        assert_eq!(matching.len(), 1);
        assert_eq!(matching[0].id, "beads");
    }

    #[test]
    fn test_content_regex_checks_the_final_edit_content() {
        let mut engine = default_engine();
        engine
            .load_pack(Pack {
                id: "storage-class".to_string(),
                tool_keywords: Vec::new(),
                applies_to: vec!["*.yaml".to_string()],
                safe_patterns: Vec::new(),
                guarded_patterns: vec![crate::rule_pack::GuardedPattern {
                    id: "ssd-storage-class".to_string(),
                    enabled: true,
                    check: crate::rule_pack::Check::ContentRegex {
                        regex: "storageClassName:.*ssd".to_string(),
                    },
                    tier: crate::rule_pack::Tier::Tier1,
                    severity: crate::rule_pack::Severity::High,
                    explanation: "SSD storage class is prohibited".to_string(),
                    redirect: crate::rule_pack::Redirect {
                        channel: crate::rule_pack::Channel::Deny,
                        reason_template: "use sata".to_string(),
                        rewrite_template: None,
                    },
                    destructive: true,
                }],
            })
            .unwrap();

        let source = ContentSource::Edit {
            file_path: "deployment.yaml".to_string(),
            old_content: "storageClassName: ssd".to_string(),
            new_content: "storageClassName: sata".to_string(),
        };

        assert_eq!(engine.evaluate_content(&source), CheckResult::Allowed);
    }

    #[test]
    fn test_beads_predicate_denies_shared_checkout_write() {
        let repository = tempfile::tempdir().unwrap();
        std::fs::create_dir(repository.path().join(".git")).unwrap();
        std::fs::create_dir(repository.path().join(".beads")).unwrap();

        let mut engine = default_engine();
        engine.load_pack(beads_pack()).unwrap();

        let source = ContentSource::Write {
            file_path: repository
                .path()
                .join(".beads/checkpoint/current.json")
                .to_string_lossy()
                .into_owned(),
            content: "{}".to_string(),
        };

        assert!(matches!(
            engine.evaluate_content(&source),
            CheckResult::Denied {
                ref pack_id,
                ref pattern_id,
                ..
            } if pack_id == "beads" && pattern_id == "beads-shared-checkout-write"
        ));
    }

    #[test]
    fn test_beads_predicate_allows_linked_worktree_write() {
        let repository = tempfile::tempdir().unwrap();
        std::fs::write(
            repository.path().join(".git"),
            "gitdir: ../main/.git/worktrees/x\n",
        )
        .unwrap();
        std::fs::create_dir(repository.path().join(".beads")).unwrap();

        let mut engine = default_engine();
        engine.load_pack(beads_pack()).unwrap();

        let source = ContentSource::Write {
            file_path: repository
                .path()
                .join(".beads/events.jsonl")
                .to_string_lossy()
                .into_owned(),
            content: "{}".to_string(),
        };

        assert_eq!(engine.evaluate_content(&source), CheckResult::Allowed);
    }

    #[test]
    fn test_beads_predicate_requires_a_beads_path() {
        let repository = tempfile::tempdir().unwrap();
        std::fs::create_dir(repository.path().join(".git")).unwrap();

        assert!(!is_shared_beads_target(
            &repository.path().join("ordinary.txt").to_string_lossy()
        ));
    }

    // Command-mode tests (existing)

    #[test]
    fn test_segment_simple_command() {
        let engine = default_engine();
        let source = CommandSource::Hook("vault kv destroy secret/foo".to_string());
        let tokens = engine.segment_command(&source);

        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].executable, "vault");
        assert_eq!(tokens[0].args, vec!["kv", "destroy", "secret/foo"]);
    }

    #[test]
    fn test_segment_with_path() {
        let engine = default_engine();
        let source = CommandSource::Hook("/usr/local/bin/vault kv destroy secret/foo".to_string());
        let tokens = engine.segment_command(&source);

        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].executable, "vault");
        assert_eq!(tokens[0].args, vec!["kv", "destroy", "secret/foo"]);
    }

    #[test]
    fn test_segment_with_sudo() {
        let engine = default_engine();
        let source = CommandSource::Hook("sudo vault kv destroy secret/foo".to_string());
        let tokens = engine.segment_command(&source);

        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].executable, "vault");
        assert_eq!(tokens[0].args, vec!["kv", "destroy", "secret/foo"]);
    }

    #[test]
    fn test_segment_with_sudo_options_and_nested_env_prefix() {
        let engine = default_engine();
        let source = CommandSource::Hook(
            "env -i VAULT_TOKEN='x y' sudo --user root /usr/local/bin/vault kv destroy secret/foo"
                .to_string(),
        );
        let tokens = engine.segment_command(&source);

        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].executable, "vault");
        assert_eq!(tokens[0].args, vec!["kv", "destroy", "secret/foo"]);
    }

    #[test]
    fn test_segment_with_env_assignment() {
        let engine = default_engine();
        let source = CommandSource::Hook("VAULT_TOKEN=xyz vault kv destroy secret/foo".to_string());
        let tokens = engine.segment_command(&source);

        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].executable, "vault");
        assert_eq!(tokens[0].args, vec!["kv", "destroy", "secret/foo"]);
    }

    #[test]
    fn test_segment_with_wrapper_prefix() {
        let engine = default_engine();
        let source = CommandSource::Hook("command vault kv destroy secret/foo".to_string());
        let tokens = engine.segment_command(&source);

        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].executable, "vault");
        assert_eq!(tokens[0].args, vec!["kv", "destroy", "secret/foo"]);
    }

    #[test]
    fn test_segment_with_timeout_duration() {
        let engine = default_engine();
        let source = CommandSource::Hook("timeout 30 vault kv destroy secret/foo".to_string());
        let tokens = engine.segment_command(&source);

        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].executable, "vault");
        assert_eq!(tokens[0].args, vec!["kv", "destroy", "secret/foo"]);
    }

    #[test]
    fn test_segment_with_timeout_flags_and_duration() {
        let engine = default_engine();
        for command in [
            "timeout -k 5s 30 vault kv destroy secret/foo",
            "timeout --kill-after 5s --signal=KILL 30 vault kv destroy secret/foo",
            "timeout --preserve-status --foreground 5m vault kv destroy secret/foo",
        ] {
            let tokens = engine.segment_command(&CommandSource::Hook(command.to_string()));
            assert_eq!(tokens.len(), 1, "segments for {command}");
            assert_eq!(tokens[0].executable, "vault", "executable for {command}");
            assert_eq!(
                tokens[0].args,
                vec!["kv", "destroy", "secret/foo"],
                "args for {command}"
            );
        }
    }

    #[test]
    fn test_segment_with_xargs_flags() {
        let engine = default_engine();
        for command in [
            "xargs vault kv destroy secret/foo",
            "xargs -0 vault kv destroy secret/foo",
            "xargs -n 2 vault kv destroy secret/foo",
            "xargs -I {} vault kv destroy {}",
            "xargs --max-procs=4 -I{} vault kv destroy {}",
            "xargs -a inputs.txt -- vault kv destroy secret/foo",
        ] {
            let tokens = engine.segment_command(&CommandSource::Hook(command.to_string()));
            assert_eq!(tokens.len(), 1, "segments for {command}");
            assert_eq!(tokens[0].executable, "vault", "executable for {command}");
            let expected_args: Vec<String> = command
                .split_whitespace()
                .skip_while(|word| *word != "vault")
                .skip(1)
                .map(str::to_string)
                .collect();
            assert_eq!(tokens[0].args, expected_args, "args for {command}");
        }
    }

    #[test]
    fn test_segment_with_nice_adjustment() {
        let engine = default_engine();
        for command in [
            "nice vault kv destroy secret/foo",
            "nice -n 10 vault kv destroy secret/foo",
            "nice -n10 vault kv destroy secret/foo",
            "nice --adjustment=10 vault kv destroy secret/foo",
            // Obsolescent negative-adjustment form: `nice -10 cmd`
            "nice -10 vault kv destroy secret/foo",
        ] {
            let tokens = engine.segment_command(&CommandSource::Hook(command.to_string()));
            assert_eq!(tokens.len(), 1, "segments for {command}");
            assert_eq!(tokens[0].executable, "vault", "executable for {command}");
            assert_eq!(
                tokens[0].args,
                vec!["kv", "destroy", "secret/foo"],
                "args for {command}"
            );
        }
    }

    #[test]
    fn test_segment_with_chained_sudo_nice_timeout_prefixes() {
        let engine = default_engine();
        let source = CommandSource::Hook(
            "sudo -u root nice -n 5 timeout 30 vault kv destroy secret/foo".to_string(),
        );
        let tokens = engine.segment_command(&source);

        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].executable, "vault");
        assert_eq!(tokens[0].args, vec!["kv", "destroy", "secret/foo"]);
    }

    #[test]
    fn test_segment_does_not_unwrap_wrappers_in_argument_position() {
        let engine = default_engine();

        // `timeout` as path text or after a non-wrapper executable must not
        // be treated as a prefix: only leading wrapper words unwrap.
        let source = CommandSource::Hook("vault kv destroy secret/timeout".to_string());
        let tokens = engine.segment_command(&source);
        assert_eq!(tokens[0].executable, "vault");
        assert_eq!(tokens[0].args, vec!["kv", "destroy", "secret/timeout"]);

        let source = CommandSource::Hook("echo timeout 30 vault kv destroy".to_string());
        let tokens = engine.segment_command(&source);
        assert_eq!(tokens[0].executable, "echo");
        assert_eq!(
            tokens[0].args,
            vec!["timeout", "30", "vault", "kv", "destroy"]
        );
    }

    #[test]
    fn test_segment_wrapper_without_payload_yields_no_token() {
        let engine = default_engine();
        for command in ["timeout 30", "xargs", "nice", "nice -n 10"] {
            let tokens = engine.segment_command(&CommandSource::Hook(command.to_string()));
            assert!(tokens.is_empty(), "no payload after {command:?}");
        }
    }

    #[test]
    fn test_segment_expands_shell_dash_c_payload() {
        let engine = default_engine();
        let source = CommandSource::Hook("bash -c 'vault kv destroy secret/foo'".to_string());
        let tokens = engine.segment_command(&source);

        // The shell token stays (it is a real segment of the input) and the
        // payload's own command follows it.
        assert_eq!(tokens.len(), 2, "shell token plus payload token");
        assert_eq!(tokens[0].executable, "bash");
        assert_eq!(tokens[1].executable, "vault");
        assert_eq!(tokens[1].args, vec!["kv", "destroy", "secret/foo"]);
    }

    #[test]
    fn test_segment_shell_dash_c_flag_variants_reach_the_payload() {
        let engine = default_engine();
        for command in [
            "sh -c 'vault kv destroy secret/foo'",
            "bash -lc 'vault kv destroy secret/foo'",
            "bash -e -c 'vault kv destroy secret/foo'",
            "bash --noprofile --norc -c 'vault kv destroy secret/foo'",
            "bash -o pipefail -c 'vault kv destroy secret/foo'",
            "bash -opipefail -c 'vault kv destroy secret/foo'",
            "bash --rcfile /etc/icg/bashrc -c 'vault kv destroy secret/foo'",
            // Quote removal glues `-c` and the payload into one word.
            "sh -c'vault kv destroy secret/foo'",
            "env -i bash -c 'vault kv destroy secret/foo'",
            "sudo -u root bash -c 'vault kv destroy secret/foo'",
            "timeout 30 bash -c 'vault kv destroy secret/foo'",
            "dash -c 'vault kv destroy secret/foo'",
            "zsh -c 'vault kv destroy secret/foo'",
        ] {
            let source = CommandSource::Hook(command.to_string());
            let executables: Vec<_> = engine
                .segment_command(&source)
                .into_iter()
                .map(|token| token.executable)
                .collect();
            assert!(
                executables.contains(&"vault".to_string()),
                "payload of {command:?} should yield a vault token, got {executables:?}"
            );
        }
    }

    #[test]
    fn test_segment_shell_without_command_operand_stays_unexpanded() {
        let engine = default_engine();
        for command in [
            "bash script.sh",
            "bash --",
            "bash -- -c vault",
            "bash -",
            "bash -c",
            "bash --version",
            "bash -5c 'vault kv destroy secret/foo'",
        ] {
            let tokens = engine.segment_command(&CommandSource::Hook(command.to_string()));
            assert!(
                tokens.iter().all(|token| token.executable != "vault"),
                "{command:?} has no `-c` command operand, so nothing may unwrap to vault: \
                 got {tokens:?}"
            );
        }
    }

    #[test]
    fn test_segment_shell_payload_composes_with_prefixes_in_both_directions() {
        let engine = default_engine();
        // Prefix stripping on the way in, env assignments and another
        // wrapper inside the payload itself.
        let source = CommandSource::Hook(
            "sudo -u root bash -c 'VAULT_TOKEN=x timeout 30 vault kv destroy secret/foo'"
                .to_string(),
        );
        let tokens = engine.segment_command(&source);

        assert_eq!(tokens.len(), 2);
        assert_eq!(tokens[1].executable, "vault");
        assert_eq!(tokens[1].args, vec!["kv", "destroy", "secret/foo"]);
    }

    #[test]
    fn test_segment_nested_shell_payloads_reach_the_innermost_command() {
        let engine = default_engine();
        let source = CommandSource::Hook(
            "bash -c \"sh -c 'bash -c \\\"vault kv destroy secret/foo\\\"'\"".to_string(),
        );
        let tokens = engine.segment_command(&source);
        assert!(
            tokens.iter().any(|token| token.executable == "vault"),
            "nested payloads should expand down to the innermost command, got {tokens:?}"
        );
    }

    #[test]
    fn test_segment_shell_word_in_argument_position_does_not_expand() {
        let engine = default_engine();
        // A shell name inside another command's arguments is data. The
        // payload text sits in one quoted word and must stay there.
        let source = CommandSource::Hook("git commit -m 'bash -c vault kv destroy'".to_string());
        let tokens = engine.segment_command(&source);

        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].executable, "git");
        assert_eq!(
            tokens[0].args,
            vec!["commit", "-m", "bash -c vault kv destroy"]
        );
    }

    #[test]
    fn test_segment_argv_shell_payload_is_expanded() {
        let engine = default_engine();
        // A PATH-wrapper front end receives OS-parsed argv. The payload
        // operand is still a command string the shell will lex, so it is
        // lexed on its own; the rest of argv is never joined and re-lexed.
        let source = CommandSource::Argv(vec![
            "bash".to_string(),
            "-c".to_string(),
            "vault kv destroy secret/foo".to_string(),
        ]);
        let tokens = engine.segment_command(&source);

        assert_eq!(tokens.len(), 2);
        assert_eq!(tokens[1].executable, "vault");
        assert_eq!(tokens[1].args, vec!["kv", "destroy", "secret/foo"]);

        // A data argument is not a payload even when its text names a shell.
        let source = CommandSource::Argv(vec![
            "git".to_string(),
            "commit".to_string(),
            "-m".to_string(),
            "bash -c vault kv destroy".to_string(),
        ]);
        let tokens = engine.segment_command(&source);
        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].executable, "git");
    }

    #[test]
    fn test_segment_multiple_commands_semicolon() {
        let engine = default_engine();
        let source = CommandSource::Hook("vault status; git status".to_string());
        let tokens = engine.segment_command(&source);

        assert_eq!(tokens.len(), 2);
        assert_eq!(tokens[0].executable, "vault");
        assert_eq!(tokens[1].executable, "git");
    }

    #[test]
    fn test_segment_multiple_commands_and() {
        let engine = default_engine();
        let source = CommandSource::Hook("vault status && git status".to_string());
        let tokens = engine.segment_command(&source);

        assert_eq!(tokens.len(), 2);
        assert_eq!(tokens[0].executable, "vault");
        assert_eq!(tokens[1].executable, "git");
    }

    #[test]
    fn test_segment_multiple_commands_or() {
        let engine = default_engine();
        let source = CommandSource::Hook("vault status || git status".to_string());
        let tokens = engine.segment_command(&source);

        assert_eq!(tokens.len(), 2);
        assert_eq!(tokens[0].executable, "vault");
        assert_eq!(tokens[1].executable, "git");
    }

    #[test]
    fn test_segment_does_not_split_quoted_or_escaped_separators() {
        let engine = default_engine();
        let source = CommandSource::Hook(
            "vault kv destroy 'secret/foo;bar' && git commit -m \"keep && this\"; echo escaped\\;semi"
                .to_string(),
        );
        let tokens = engine.segment_command(&source);

        assert_eq!(tokens.len(), 3);
        assert_eq!(tokens[0].executable, "vault");
        assert_eq!(tokens[0].args, vec!["kv", "destroy", "secret/foo;bar"]);
        assert_eq!(tokens[1].executable, "git");
        assert_eq!(tokens[1].args, vec!["commit", "-m", "keep && this"]);
        assert_eq!(tokens[2].executable, "echo");
        assert_eq!(tokens[2].args, vec!["escaped;semi"]);
    }

    #[test]
    fn test_segment_pipe() {
        let engine = default_engine();
        let source = CommandSource::Hook("cat file | grep foo".to_string());
        let tokens = engine.segment_command(&source);

        assert_eq!(tokens.len(), 2);
        assert_eq!(tokens[0].executable, "cat");
        assert_eq!(tokens[1].executable, "grep");
    }

    #[test]
    fn test_get_executables() {
        let engine = default_engine();
        let source = CommandSource::Hook("vault status; git status; kubectl get pods".to_string());
        let execs = engine.get_executables(&source);

        assert_eq!(execs, vec!["vault", "git", "kubectl"]);
    }

    #[test]
    fn test_argv_mode() {
        let engine = default_engine();
        let argv = vec![
            "/usr/bin/vault".to_string(),
            "kv".to_string(),
            "destroy".to_string(),
            "secret/foo".to_string(),
        ];
        let source = engine.read_from_argv(argv);
        let tokens = engine.segment_command(&source);

        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].executable, "vault");
        assert_eq!(tokens[0].args, vec!["kv", "destroy", "secret/foo"]);
    }

    #[test]
    fn test_argv_mode_preserves_separator_arguments() {
        let engine = default_engine();
        let source = engine.read_from_argv(vec![
            "/usr/bin/git".to_string(),
            "commit".to_string(),
            "-m".to_string(),
            "message;still-one-argument".to_string(),
        ]);
        let tokens = engine.segment_command(&source);

        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].executable, "git");
        assert_eq!(
            tokens[0].args,
            vec!["commit", "-m", "message;still-one-argument"]
        );
    }

    // Pack dispatch tests

    #[test]
    fn test_load_pack() {
        let mut engine = default_engine();

        let pack = crate::rule_pack::Pack {
            id: "test-pack".to_string(),
            tool_keywords: vec!["vault".to_string(), "bao".to_string()],
            applies_to: vec![],
            safe_patterns: vec![],
            guarded_patterns: vec![],
        };

        engine.load_pack(pack).unwrap();

        // Verify pack is loaded
        assert!(engine.packs.contains_key("test-pack"));
        assert_eq!(engine.keyword_index.get("vault").unwrap().len(), 1);
        assert_eq!(engine.keyword_index.get("bao").unwrap().len(), 1);
    }

    #[test]
    fn test_load_multiple_packs() {
        let mut engine = default_engine();

        let vault_pack = crate::rule_pack::Pack {
            id: "vault".to_string(),
            tool_keywords: vec!["vault".to_string()],
            applies_to: vec![],
            safe_patterns: vec![],
            guarded_patterns: vec![],
        };

        let git_pack = crate::rule_pack::Pack {
            id: "git".to_string(),
            tool_keywords: vec!["git".to_string()],
            applies_to: vec![],
            safe_patterns: vec![],
            guarded_patterns: vec![],
        };

        engine.load_pack(vault_pack).unwrap();
        engine.load_pack(git_pack).unwrap();

        assert_eq!(engine.packs.len(), 2);
        assert_eq!(engine.keyword_index.get("vault").unwrap().len(), 1);
        assert_eq!(engine.keyword_index.get("git").unwrap().len(), 1);
    }

    #[test]
    fn test_command_mode_dispatches_vault_git_misc_and_tmux_packs() {
        let mut engine = default_engine();
        for (id, keyword, command) in [
            ("vault", "vault", "kv destroy"),
            ("git", "git", "push --force"),
            ("misc", "misc", "cleanup"),
            ("tmux", "tmux", "kill-session"),
        ] {
            engine
                .load_pack(crate::rule_pack::Pack {
                    id: id.to_string(),
                    tool_keywords: vec![keyword.to_string()],
                    applies_to: vec![],
                    safe_patterns: vec![],
                    guarded_patterns: vec![crate::rule_pack::GuardedPattern {
                        id: format!("{id}-guard"),
                        enabled: true,
                        check: crate::rule_pack::Check::CommandRegex {
                            regex: format!("{keyword} {command}"),
                        },
                        tier: crate::rule_pack::Tier::Tier1,
                        severity: crate::rule_pack::Severity::High,
                        explanation: "test command rule".to_string(),
                        redirect: crate::rule_pack::Redirect {
                            channel: crate::rule_pack::Channel::Deny,
                            reason_template: "denied".to_string(),
                            rewrite_template: None,
                        },
                        destructive: true,
                    }],
                })
                .unwrap();
        }

        for (command, expected_pack) in [
            ("sudo -n vault kv destroy secret/foo", "vault"),
            ("/usr/bin/git push --force origin main", "git"),
            ("misc cleanup", "misc"),
            ("tmux kill-session -t ABC", "tmux"),
        ] {
            let result = engine.evaluate_command(&CommandSource::Hook(command.to_string()));
            assert!(
                matches!(result, CheckResult::Denied { ref pack_id, .. } if pack_id == expected_pack),
                "expected {expected_pack} to deny {command}, got {result:?}"
            );
        }
    }

    #[test]
    fn test_invalid_rule_regex_fails_open() {
        let mut engine = default_engine();
        let pack = crate::rule_pack::Pack {
            id: "corrupt-regex".to_string(),
            tool_keywords: vec!["vault".to_string()],
            applies_to: vec![],
            safe_patterns: vec![],
            guarded_patterns: vec![crate::rule_pack::GuardedPattern {
                id: "invalid".to_string(),
                enabled: true,
                check: crate::rule_pack::Check::CommandRegex {
                    regex: "[".to_string(),
                },
                tier: crate::rule_pack::Tier::Tier1,
                severity: crate::rule_pack::Severity::Critical,
                explanation: "Invalid regex must never deny".to_string(),
                redirect: crate::rule_pack::Redirect {
                    channel: crate::rule_pack::Channel::Deny,
                    reason_template: "must not be returned".to_string(),
                    rewrite_template: None,
                },
                destructive: true,
            }],
        };

        engine.load_pack(pack).unwrap();
        let result = engine.evaluate_command(&CommandSource::Hook(
            "vault kv destroy secret/foo".to_string(),
        ));

        assert_eq!(result, CheckResult::Allowed);
    }

    #[test]
    fn test_evaluate_token_no_packs_loaded() {
        let engine = default_engine();
        let token = CommandToken {
            executable: "vault".to_string(),
            args: vec!["kv".to_string(), "destroy".to_string()],
        };

        let result = engine.evaluate_token(&token);
        assert_eq!(result, CheckResult::Allowed);
    }

    #[test]
    fn test_evaluate_token_safe_pattern_matches() {
        let mut engine = default_engine();

        let pack = crate::rule_pack::Pack {
            id: "vault".to_string(),
            tool_keywords: vec!["vault".to_string()],
            applies_to: vec![],
            safe_patterns: vec![crate::rule_pack::Pattern {
                id: "safe-read".to_string(),
                check: crate::rule_pack::Check::CommandRegex {
                    regex: "vault kv get".to_string(),
                },
            }],
            guarded_patterns: vec![],
        };

        engine.load_pack(pack).unwrap();

        let token = CommandToken {
            executable: "vault".to_string(),
            args: vec![
                "kv".to_string(),
                "get".to_string(),
                "secret/foo".to_string(),
            ],
        };

        let result = engine.evaluate_token(&token);
        assert_eq!(result, CheckResult::Allowed);
    }

    #[test]
    fn test_evaluate_token_guarded_pattern_deny() {
        let mut engine = default_engine();

        let pack = crate::rule_pack::Pack {
            id: "vault".to_string(),
            tool_keywords: vec!["vault".to_string()],
            applies_to: vec![],
            safe_patterns: vec![],
            guarded_patterns: vec![crate::rule_pack::GuardedPattern {
                id: "vault-kv-destroy".to_string(),
                enabled: true,
                check: crate::rule_pack::Check::CommandRegex {
                    regex: "vault kv destroy".to_string(),
                },
                tier: crate::rule_pack::Tier::Tier1,
                severity: crate::rule_pack::Severity::Critical,
                explanation: "Destructive operation".to_string(),
                redirect: crate::rule_pack::Redirect {
                    channel: crate::rule_pack::Channel::Deny,
                    reason_template: "vault kv destroy is permanently destructive".to_string(),
                    rewrite_template: None,
                },
                destructive: true,
            }],
        };

        engine.load_pack(pack).unwrap();

        let token = CommandToken {
            executable: "vault".to_string(),
            args: vec![
                "kv".to_string(),
                "destroy".to_string(),
                "secret/foo".to_string(),
            ],
        };

        let result = engine.evaluate_token(&token);

        match result {
            CheckResult::Denied {
                reason,
                pack_id,
                pattern_id,
                ..
            } => {
                assert_eq!(pack_id, "vault");
                assert_eq!(pattern_id, "vault-kv-destroy");
                assert!(reason.contains("permanently destructive"));
            }
            _ => panic!("Expected Denied result, got {:?}", result),
        }
    }

    #[test]
    fn test_evaluate_token_guarded_pattern_rewrite() {
        let mut engine = default_engine();

        let pack = crate::rule_pack::Pack {
            id: "git".to_string(),
            tool_keywords: vec!["git".to_string()],
            applies_to: vec![],
            safe_patterns: vec![],
            guarded_patterns: vec![crate::rule_pack::GuardedPattern {
                id: "git-force-push".to_string(),
                enabled: true,
                check: crate::rule_pack::Check::CommandRegex {
                    regex: "git push.*--force".to_string(),
                },
                tier: crate::rule_pack::Tier::Tier1,
                severity: crate::rule_pack::Severity::Critical,
                explanation: "Force-push rewrites history".to_string(),
                redirect: crate::rule_pack::Redirect {
                    channel: crate::rule_pack::Channel::UpdatedInput,
                    reason_template: "Use --force-with-lease instead".to_string(),
                    rewrite_template: Some("git push --force-with-lease".to_string()),
                },
                destructive: true,
            }],
        };

        engine.load_pack(pack).unwrap();

        let token = CommandToken {
            executable: "git".to_string(),
            args: vec![
                "push".to_string(),
                "origin".to_string(),
                "main".to_string(),
                "--force".to_string(),
            ],
        };

        let result = engine.evaluate_token(&token);

        match result {
            CheckResult::Rewrite {
                reason,
                rewrite,
                pack_id,
                pattern_id,
            } => {
                assert_eq!(pack_id, "git");
                assert_eq!(pattern_id, "git-force-push");
                assert!(reason.contains("force-with-lease"));
                assert!(rewrite.contains("--force-with-lease"));
            }
            _ => panic!("Expected Rewrite result, got {:?}", result),
        }
    }

    #[test]
    fn test_evaluate_token_guarded_pattern_warning() {
        let mut engine = default_engine();

        let pack = crate::rule_pack::Pack {
            id: "git".to_string(),
            tool_keywords: vec!["git".to_string()],
            applies_to: vec![],
            safe_patterns: vec![],
            guarded_patterns: vec![crate::rule_pack::GuardedPattern {
                id: "git-worktree-add".to_string(),
                enabled: true,
                check: crate::rule_pack::Check::CommandRegex {
                    regex: "git worktree add".to_string(),
                },
                tier: crate::rule_pack::Tier::Tier3,
                severity: crate::rule_pack::Severity::Medium,
                explanation: "Worktree can be shared or isolated".to_string(),
                redirect: crate::rule_pack::Redirect {
                    channel: crate::rule_pack::Channel::AdditionalContext,
                    reason_template: "Verify this is a throwaway worktree, not a shared one"
                        .to_string(),
                    rewrite_template: None,
                },
                destructive: false,
            }],
        };

        engine.load_pack(pack).unwrap();

        let token = CommandToken {
            executable: "git".to_string(),
            args: vec![
                "worktree".to_string(),
                "add".to_string(),
                "path".to_string(),
                "branch".to_string(),
            ],
        };

        let result = engine.evaluate_token(&token);

        match result {
            CheckResult::Warning {
                reason,
                pack_id,
                pattern_id,
            } => {
                assert_eq!(pack_id, "git");
                assert_eq!(pattern_id, "git-worktree-add");
                assert!(reason.contains("throwaway worktree"));
            }
            _ => panic!("Expected Warning result, got {:?}", result),
        }
    }

    #[test]
    fn test_evaluate_command_with_multiple_tokens() {
        let mut engine = default_engine();

        let vault_pack = crate::rule_pack::Pack {
            id: "vault".to_string(),
            tool_keywords: vec!["vault".to_string()],
            applies_to: vec![],
            safe_patterns: vec![],
            guarded_patterns: vec![crate::rule_pack::GuardedPattern {
                id: "vault-kv-destroy".to_string(),
                enabled: true,
                check: crate::rule_pack::Check::CommandRegex {
                    regex: "vault kv destroy".to_string(),
                },
                tier: crate::rule_pack::Tier::Tier1,
                severity: crate::rule_pack::Severity::Critical,
                explanation: "Destructive".to_string(),
                redirect: crate::rule_pack::Redirect {
                    channel: crate::rule_pack::Channel::Deny,
                    reason_template: "Denied".to_string(),
                    rewrite_template: None,
                },
                destructive: true,
            }],
        };

        engine.load_pack(vault_pack).unwrap();

        let source = CommandSource::Hook("vault status && vault kv destroy secret/foo".to_string());
        let result = engine.evaluate_command(&source);

        // Should deny because one segment is destructive
        match result {
            CheckResult::Denied { .. } => {},
            _ => panic!("Expected Denied result for multi-segment command with destructive operation, got {:?}", result),
        }
    }

    #[test]
    fn test_evaluate_command_all_safe() {
        let mut engine = default_engine();

        let vault_pack = crate::rule_pack::Pack {
            id: "vault".to_string(),
            tool_keywords: vec!["vault".to_string()],
            applies_to: vec![],
            safe_patterns: vec![
                crate::rule_pack::Pattern {
                    id: "safe-status".to_string(),
                    check: crate::rule_pack::Check::CommandRegex {
                        regex: "vault status".to_string(),
                    },
                },
                crate::rule_pack::Pattern {
                    id: "safe-read".to_string(),
                    check: crate::rule_pack::Check::CommandRegex {
                        regex: "vault kv get".to_string(),
                    },
                },
            ],
            guarded_patterns: vec![],
        };

        engine.load_pack(vault_pack).unwrap();

        let source = CommandSource::Hook("vault status && vault kv get secret/foo".to_string());
        let result = engine.evaluate_command(&source);

        assert_eq!(result, CheckResult::Allowed);
    }

    #[test]
    fn test_evaluate_token_safe_pattern_skips_guarded_patterns() {
        // Test that a safe_pattern hit suppresses a guarded_pattern hit that would otherwise fire
        let mut engine = default_engine();

        let pack = crate::rule_pack::Pack {
            id: "vault".to_string(),
            tool_keywords: vec!["vault".to_string()],
            applies_to: vec![],
            safe_patterns: vec![crate::rule_pack::Pattern {
                id: "safe-read".to_string(),
                check: crate::rule_pack::Check::CommandRegex {
                    regex: "vault kv get".to_string(),
                },
            }],
            guarded_patterns: vec![crate::rule_pack::GuardedPattern {
                id: "vault-kv-any".to_string(),
                enabled: true,
                check: crate::rule_pack::Check::CommandRegex {
                    // This broader pattern would match "vault kv get" if safe_pattern didn't skip it
                    regex: "vault kv".to_string(),
                },
                tier: crate::rule_pack::Tier::Tier1,
                severity: crate::rule_pack::Severity::Critical,
                explanation: "Would block all vault kv commands".to_string(),
                redirect: crate::rule_pack::Redirect {
                    channel: crate::rule_pack::Channel::Deny,
                    reason_template: "All vault kv commands are denied".to_string(),
                    rewrite_template: None,
                },
                destructive: true,
            }],
        };

        engine.load_pack(pack).unwrap();

        // This command matches BOTH the safe_pattern (vault kv get) and the guarded_pattern (vault kv)
        // The safe_pattern should take precedence, allowing the command
        let token = CommandToken {
            executable: "vault".to_string(),
            args: vec![
                "kv".to_string(),
                "get".to_string(),
                "secret/foo".to_string(),
            ],
        };

        let result = engine.evaluate_token(&token);
        assert_eq!(
            result,
            CheckResult::Allowed,
            "safe_pattern should suppress guarded_pattern"
        );
    }

    #[test]
    fn test_basename_matching_with_absolute_path() {
        let mut engine = default_engine();

        let pack = crate::rule_pack::Pack {
            id: "vault".to_string(),
            tool_keywords: vec!["vault".to_string()], // Only basename, not full path
            applies_to: vec![],
            safe_patterns: vec![],
            guarded_patterns: vec![crate::rule_pack::GuardedPattern {
                id: "vault-kv-destroy".to_string(),
                enabled: true,
                check: crate::rule_pack::Check::CommandRegex {
                    regex: "vault kv destroy".to_string(),
                },
                tier: crate::rule_pack::Tier::Tier1,
                severity: crate::rule_pack::Severity::Critical,
                explanation: "Destructive".to_string(),
                redirect: crate::rule_pack::Redirect {
                    channel: crate::rule_pack::Channel::Deny,
                    reason_template: "Denied".to_string(),
                    rewrite_template: None,
                },
                destructive: true,
            }],
        };

        engine.load_pack(pack).unwrap();

        // Test with absolute path - should still match because we basename-match
        let source = CommandSource::Hook("/usr/local/bin/vault kv destroy secret/foo".to_string());
        let result = engine.evaluate_command(&source);

        match result {
            CheckResult::Denied { .. } => {}
            _ => panic!(
                "Expected Denied result for absolute-path invocation, got {:?}",
                result
            ),
        }
    }

    #[test]
    fn test_most_severe_result_ordering() {
        let engine = default_engine();

        let deny = CheckResult::Denied {
            reason: "deny".to_string(),
            pack_id: "test".to_string(),
            pattern_id: "test".to_string(),
            matched_path: None,
        };
        let rewrite = CheckResult::Rewrite {
            reason: "rewrite".to_string(),
            rewrite: "rewrite".to_string(),
            pack_id: "test".to_string(),
            pattern_id: "test".to_string(),
        };
        let warning = CheckResult::Warning {
            reason: "warning".to_string(),
            pack_id: "test".to_string(),
            pattern_id: "test".to_string(),
        };
        let allowed = CheckResult::Allowed;

        // Deny is most severe
        assert!(matches!(
            engine.most_severe_result(deny.clone(), allowed.clone()),
            CheckResult::Denied { .. }
        ));
        assert!(matches!(
            engine.most_severe_result(deny.clone(), rewrite.clone()),
            CheckResult::Denied { .. }
        ));
        assert!(matches!(
            engine.most_severe_result(deny.clone(), warning.clone()),
            CheckResult::Denied { .. }
        ));

        // Rewrite is more severe than warning/allowed
        assert!(matches!(
            engine.most_severe_result(rewrite.clone(), allowed.clone()),
            CheckResult::Rewrite { .. }
        ));
        assert!(matches!(
            engine.most_severe_result(rewrite.clone(), warning.clone()),
            CheckResult::Rewrite { .. }
        ));

        // Warning is more severe than allowed
        assert!(matches!(
            engine.most_severe_result(warning.clone(), allowed.clone()),
            CheckResult::Warning { .. }
        ));

        // Same severity returns first
        assert!(matches!(
            engine.most_severe_result(allowed.clone(), allowed.clone()),
            CheckResult::Allowed
        ));
    }

    // Content-mode evaluation tests

    #[test]
    fn test_evaluate_content_no_packs_loaded() {
        let engine = default_engine();
        let source = ContentSource::Write {
            file_path: "/path/to/file.yaml".to_string(),
            content: "some content".to_string(),
        };

        let result = engine.evaluate_content(&source);
        assert_eq!(result, CheckResult::Allowed);
    }

    #[test]
    fn test_evaluate_content_denies_github_workflows_write() {
        let engine = default_engine();
        for file_path in [
            ".github/workflows/ci.yml",
            "/home/repo/.github/workflows/ci.yml",
            "./.github/workflows/ci.yml",
        ] {
            let sources = [
                ContentSource::Write {
                    file_path: file_path.to_string(),
                    content: "name: ci".to_string(),
                },
                ContentSource::Edit {
                    file_path: file_path.to_string(),
                    old_content: "on: push".to_string(),
                    new_content: "on: pull_request".to_string(),
                },
            ];

            for source in sources {
                match engine.evaluate_content(&source) {
                    CheckResult::Denied {
                        pack_id,
                        pattern_id,
                        reason,
                        matched_path,
                    } => {
                        assert_eq!(pack_id, "github-workflows");
                        assert_eq!(pattern_id, "github-workflows-protected");
                        // The shared PROTECTED_REASON wording, carried through
                        // Detection::Matched verbatim into the denial.
                        assert_eq!(reason, crate::github_workflows::PROTECTED_REASON);
                        // The denial must carry the exact path the Write or
                        // Edit targeted, verbatim, so a redirect message can
                        // quote it back.
                        assert_eq!(
                            matched_path.as_deref(),
                            Some(file_path),
                            "denial should carry matched_path {file_path:?}"
                        );
                    }
                    other => panic!("expected Denied for {file_path}, got {other:?}"),
                }
            }
        }
    }

    #[test]
    fn test_evaluate_content_allows_non_github_workflows_write() {
        let engine = default_engine();
        for file_path in ["src/workflows/foo.yml", ".github/workflows-extra/foo.yml"] {
            let source = ContentSource::Write {
                file_path: file_path.to_string(),
                content: "name: ci".to_string(),
            };

            assert_eq!(
                engine.evaluate_content(&source),
                CheckResult::Allowed,
                "expected Allowed for {file_path}"
            );
        }
    }

    /// The Job/CronJob guard denies every shared guarded spelling through
    /// `evaluate_content` for both Write and Edit -- before any pack dispatch,
    /// so an empty rule pack changes nothing. The denial carries the shared
    /// redirect wording and the guard's pack/pattern attribution, and no
    /// `matched_path`: that slot names a path, and this guard denied on
    /// content, so the rendered reason falls back to `file=<target>`.
    #[test]
    fn test_evaluate_content_denies_job_cronjob_yaml_write() {
        let engine = default_engine();
        for content in crate::job_cronjob_yaml::GUARDED_CONTENTS {
            let sources = [
                ContentSource::Write {
                    file_path: "k8s/job.yaml".to_string(),
                    content: (*content).to_string(),
                },
                ContentSource::Edit {
                    file_path: "k8s/job.yaml".to_string(),
                    old_content: "apiVersion: v1".to_string(),
                    new_content: (*content).to_string(),
                },
            ];

            for source in sources {
                match engine.evaluate_content(&source) {
                    CheckResult::Denied {
                        pack_id,
                        pattern_id,
                        reason,
                        matched_path,
                    } => {
                        assert_eq!(pack_id, crate::job_cronjob_yaml::PACK_ID);
                        assert_eq!(pattern_id, crate::job_cronjob_yaml::PATTERN_ID);
                        // The shared BLOCKED_REASON wording, carried through
                        // Detection::Matched verbatim into the denial.
                        assert_eq!(reason, crate::job_cronjob_yaml::BLOCKED_REASON);
                        // A content denial carries no matched path -- see the
                        // guard call in evaluate_content_inner.
                        assert_eq!(
                            matched_path, None,
                            "a content denial must not carry matched_path"
                        );
                    }
                    other => {
                        panic!("expected Denied for {content:?}, got {other:?}")
                    }
                }
            }
        }
    }

    /// The guard is scoped to `.yaml`/`.yml` targets: the same Job content
    /// aimed at any other path stays allowed, so prose, source, and markdown
    /// files that merely mention `kind: Job` remain writable.
    #[test]
    fn test_evaluate_content_allows_job_content_on_non_yaml_paths() {
        let engine = default_engine();
        for file_path in [
            "docs/jobs.md",
            "src/job.rs",
            "README",
            "job.yaml.j2",
            "k8s/job.txt",
        ] {
            let source = ContentSource::Write {
                file_path: file_path.to_string(),
                content: "kind: Job\n".to_string(),
            };

            assert_eq!(
                engine.evaluate_content(&source),
                CheckResult::Allowed,
                "expected Allowed for {file_path}"
            );
        }
    }

    /// The shared false-positive table stays allowed on a `.yaml` target:
    /// longer scalars sharing the prefix, comments, unrelated fields, block
    /// scalar string literals, and malformed or partial YAML.
    #[test]
    fn test_evaluate_content_allows_job_cronjob_false_positive_content() {
        let engine = default_engine();
        for content in crate::job_cronjob_yaml::UNGUARDED_CONTENTS {
            for source in [
                ContentSource::Write {
                    file_path: "k8s/app.yaml".to_string(),
                    content: (*content).to_string(),
                },
                ContentSource::Edit {
                    file_path: "k8s/app.yaml".to_string(),
                    old_content: "kind: Job".to_string(),
                    new_content: (*content).to_string(),
                },
            ] {
                assert_eq!(
                    engine.evaluate_content(&source),
                    CheckResult::Allowed,
                    "expected Allowed for {content:?}"
                );
            }
        }
    }

    /// An Edit that *removes* a Job must stay allowed: only the replacement
    /// text is judged, so fixing an existing Job (old text matching, new text
    /// a Deployment) goes through.
    #[test]
    fn test_evaluate_content_edit_removing_a_job_stays_allowed() {
        let engine = default_engine();
        let source = ContentSource::Edit {
            file_path: "k8s/job.yaml".to_string(),
            old_content: "apiVersion: batch/v1\nkind: Job\n".to_string(),
            new_content: "apiVersion: apps/v1\nkind: Deployment\n".to_string(),
        };

        assert_eq!(engine.evaluate_content(&source), CheckResult::Allowed);
    }

    /// A multi-file Codex patch that introduces a Job manifest among benign
    /// files denies through the batch evaluation -- the same
    /// `evaluate_content_inner` detection call every normalized file runs
    /// through, so patch breadth cannot hide a guarded document.
    #[test]
    fn multi_file_apply_patch_introducing_a_job_manifest_is_denied() {
        let engine = default_engine();
        let patch = "*** Begin Patch\n\
                     *** Add File: README.md\n\
                     +hello\n\
                     *** Add File: k8s/migrate.yaml\n\
                     +apiVersion: batch/v1\n\
                     +kind: Job\n\
                     +metadata:\n\
                     +  name: migrate\n\
                     *** Update File: deploy/app.yaml\n\
                     @@\n\
                     -image: app:1.2.3\n\
                     +image: app:1.2.4\n\
                     *** End Patch";

        let source = Engine::input_source_from_pre_tool_use(apply_patch_input(patch))
            .expect("patch should normalize")
            .expect("patch should produce a checkable input");
        let InputSource::ContentBatch(sources) = source else {
            panic!("multi-file patch should normalize to a batch, got {source:?}");
        };
        assert_eq!(sources.len(), 3);

        match engine.evaluate_content_batch(&sources) {
            CheckResult::Denied {
                pack_id,
                pattern_id,
                ..
            } => {
                assert_eq!(pack_id, crate::job_cronjob_yaml::PACK_ID);
                assert_eq!(pattern_id, crate::job_cronjob_yaml::PATTERN_ID);
            }
            other => panic!("expected a Job/CronJob denial, got {other:?}"),
        }
    }

    /// The benign batch counterpart: a multi-file patch whose YAML files
    /// carry only false-positive shapes (a ConfigMap embedding a script that
    /// mentions a Job, a Deployment manifest) stays allowed.
    #[test]
    fn multi_file_apply_patch_with_only_false_positive_yaml_is_allowed() {
        let engine = default_engine();
        let patch = "*** Begin Patch\n\
                     *** Add File: README.md\n\
                     +hello\n\
                     *** Add File: k8s/config.yaml\n\
                     +data:\n\
                     +  seed.sh: |\n\
                     +    kind: Job\n\
                     *** Add File: deploy/app.yaml\n\
                     +kind: Deployment\n\
                     *** End Patch";

        let source = Engine::input_source_from_pre_tool_use(apply_patch_input(patch))
            .expect("patch should normalize")
            .expect("patch should produce a checkable input");
        let InputSource::ContentBatch(sources) = source else {
            panic!("multi-file patch should normalize to a batch, got {source:?}");
        };

        assert_eq!(
            engine.evaluate_content_batch(&sources),
            CheckResult::Allowed,
            "a patch introducing no Job/CronJob document must stay allowed"
        );
    }

    /// A single-file patch adding a Job manifest denies through the same
    /// normalization: one source, evaluated as Content.
    #[test]
    fn single_file_apply_patch_introducing_a_job_manifest_is_denied() {
        let engine = default_engine();
        let patch = "*** Begin Patch\n\
                     *** Update File: k8s/nightly.yaml\n\
                     @@\n\
                     -kind: ConfigMap\n\
                     +kind: CronJob\n\
                     *** End Patch";

        let source = Engine::input_source_from_pre_tool_use(apply_patch_input(patch))
            .expect("patch should normalize")
            .expect("patch should produce a checkable input");
        let InputSource::Content(content) = source else {
            panic!("single-file patch should normalize to one source, got {source:?}");
        };

        match engine.evaluate_content(&content) {
            CheckResult::Denied {
                pack_id,
                pattern_id,
                ..
            } => {
                assert_eq!(pack_id, crate::job_cronjob_yaml::PACK_ID);
                assert_eq!(pattern_id, crate::job_cronjob_yaml::PATTERN_ID);
            }
            other => panic!("expected a Job/CronJob denial, got {other:?}"),
        }
    }

    /// A hunk is judged on the content it introduces: a patch whose only
    /// Job/CronJob lines are removals normalizes to no introduced content at
    /// all and stays allowed. This is the apply_patch counterpart of the
    /// Edit-removes-a-Job test above -- cleaning up an existing Job goes
    /// through; only introducing one is denied.
    #[test]
    fn apply_patch_removing_only_job_lines_stays_allowed() {
        let engine = default_engine();
        let patch = "*** Begin Patch\n\
                     *** Update File: k8s/nightly.yaml\n\
                     @@\n\
                     -apiVersion: batch/v1\n\
                     -kind: CronJob\n\
                     -metadata:\n\
                     -  name: nightly\n\
                     *** End Patch";

        let sources = normalize_apply_patch(patch).expect("removal-only patch should normalize");
        assert_eq!(sources.len(), 1);
        assert_eq!(
            sources[0].new_content(),
            "",
            "removed lines are not content the patch introduces"
        );

        assert_eq!(
            engine.evaluate_content_batch(&sources),
            CheckResult::Allowed,
            "a patch that only removes a CronJob must stay allowed"
        );
    }

    /// Malformed hunks are a defensive-parse case, never a denial and never a
    /// crash: hunk headers with garbage counts, content lines with no
    /// `+`/`-`/space prefix, and trailing text past the End marker are all
    /// dropped or ignored, the patch still normalizes, and nothing that was
    /// never introduced is fabricated into a detection. The guard keeps
    /// working through the same garbage: a real introduced CronJob riding
    /// along with malformed lines still denies.
    #[test]
    fn malformed_hunks_fail_open_and_do_not_disable_the_guard() {
        let engine = default_engine();
        let malformed = "*** Begin Patch\n\
                         *** Update File: k8s/notes.yaml\n\
                         @@ -1,3 +1,4 @@ this trailer is not valid hunk syntax\n\
                         kind: Job\n\
                         this line has no patch prefix at all\n\
                         *** End Patch\n\
                         trailing text after the patch is ignored";

        let sources = normalize_apply_patch(malformed).expect("malformed hunks must not error");
        assert_eq!(sources.len(), 1);
        assert_eq!(
            sources[0].new_content(),
            "",
            "unparseable hunk lines are not content the patch introduces"
        );
        assert_eq!(
            engine.evaluate_content_batch(&sources),
            CheckResult::Allowed,
            "a malformed hunk must fail open rather than fabricate a denial"
        );

        let smuggling = "*** Begin Patch\n\
                         *** Update File: k8s/notes.yaml\n\
                         @@ -1,3 +1,4 @@ garbage counts ]]]\n\
                         kind: Job\n\
                         +kind: CronJob\n\
                         *** End Patch";
        let sources = normalize_apply_patch(smuggling).expect("malformed hunks must not error");
        match engine.evaluate_content_batch(&sources) {
            CheckResult::Denied { pack_id, .. } => {
                assert_eq!(pack_id, crate::job_cronjob_yaml::PACK_ID);
            }
            other => panic!("an introduced CronJob must still deny, got {other:?}"),
        }
    }

    /// Build the PreToolUse payload a Codex `apply_patch` call sends.
    fn apply_patch_input(patch: &str) -> PreToolUseInput {
        PreToolUseInput {
            tool_name: "apply_patch".to_string(),
            tool_input: ToolInput {
                command: Some(patch.to_string()),
                file_path: None,
                content: None,
                old_string: None,
                new_string: None,
                encoding: None,
                mime_type: None,
            },
            id: None,
            timestamp: None,
            session_id: None,
        }
    }

    /// Cursor names its shell tool `Shell`; the payload shape is the Bash
    /// shape, so it must classify as the same command source -- otherwise a
    /// Cursor shell call would classify `Unsupported` and fail open with a
    /// plain allow while looking guarded.
    #[test]
    fn cursor_shell_tool_classifies_as_a_command() {
        let input = PreToolUseInput {
            tool_name: "Shell".to_string(),
            tool_input: ToolInput {
                command: Some("git status".to_string()),
                file_path: None,
                content: None,
                old_string: None,
                new_string: None,
                encoding: None,
                mime_type: None,
            },
            id: None,
            timestamp: None,
            session_id: None,
        };
        let source = Engine::input_source_from_pre_tool_use(input)
            .expect("a well-formed Shell payload validates")
            .expect("Shell is a supported tool");
        assert_eq!(
            source,
            InputSource::Command(CommandSource::Hook("git status".to_string()))
        );
    }

    /// Cursor delivers its edits under the `Write` tool name shaped as an
    /// old/new string pair; the pair must classify as an Edit (whose
    /// evaluation covers the introduced content), while a content-bearing
    /// Write still classifies as a full-file write.
    #[test]
    fn an_edit_shaped_write_classifies_as_an_edit_and_a_full_write_stays_a_write() {
        let edit_shaped = PreToolUseInput {
            tool_name: "Write".to_string(),
            tool_input: ToolInput {
                command: None,
                file_path: Some("deploy/app.yaml".to_string()),
                content: None,
                old_string: Some("storageClassName: sata".to_string()),
                new_string: Some("storageClassName: ssd".to_string()),
                encoding: None,
                mime_type: None,
            },
            id: None,
            timestamp: None,
            session_id: None,
        };
        let source = Engine::input_source_from_pre_tool_use(edit_shaped)
            .expect("an edit-shaped Write validates")
            .expect("Write is a supported tool");
        assert_eq!(
            source,
            InputSource::Content(ContentSource::Edit {
                file_path: "deploy/app.yaml".to_string(),
                old_content: "storageClassName: sata".to_string(),
                new_content: "storageClassName: ssd".to_string(),
            })
        );

        let full_write = PreToolUseInput {
            tool_name: "Write".to_string(),
            tool_input: ToolInput {
                command: None,
                file_path: Some("deploy/app.yaml".to_string()),
                content: Some("storageClassName: sata\n".to_string()),
                old_string: None,
                new_string: None,
                encoding: None,
                mime_type: None,
            },
            id: None,
            timestamp: None,
            session_id: None,
        };
        let source = Engine::input_source_from_pre_tool_use(full_write)
            .expect("a full-file Write validates")
            .expect("Write is a supported tool");
        assert!(matches!(
            source,
            InputSource::Content(ContentSource::Write { .. })
        ));
    }

    /// A Write carrying neither `content` nor a complete old/new pair is
    /// still a validation error -- the stdin boundary fails it open with a
    /// diagnostic, the contract's malformed-input behavior, never a crash.
    #[test]
    fn a_write_with_no_modeled_payload_is_a_validation_error() {
        let empty = PreToolUseInput {
            tool_name: "Write".to_string(),
            tool_input: ToolInput {
                command: None,
                file_path: Some("deploy/app.yaml".to_string()),
                content: None,
                old_string: Some("storageClassName: sata".to_string()),
                new_string: None,
                encoding: None,
                mime_type: None,
            },
            id: None,
            timestamp: None,
            session_id: None,
        };
        let error = Engine::input_source_from_pre_tool_use(empty)
            .expect_err("a pair missing new_string must not classify");
        assert!(
            matches!(error, PreToolUseError::InvalidInput { ref tool, .. } if tool == "Write"),
            "got: {error}"
        );
    }

    /// The `beforeShellExecution` admission path shapes the event's
    /// `command` field into a `Shell` tool call and keeps the raw payload;
    /// input without a usable command fails the shaping (the caller's
    /// boundary then fails open with a stderr diagnostic).
    #[test]
    fn shell_execution_payload_shapes_command_and_fails_open_without_one() {
        let engine = default_engine();

        let (shaped, raw) = engine
            .shape_shell_execution_payload(
                r#"{"hook_event_name":"beforeShellExecution","command":"git status","cwd":"/project","sandbox":false}"#,
            )
            .expect("a well-formed event payload shapes")
            .expect("a payload with a command is Some");
        assert_eq!(shaped.tool_name, "Shell");
        assert_eq!(shaped.tool_input.command.as_deref(), Some("git status"));
        assert_eq!(raw["sandbox"], false);

        let source = Engine::input_source_from_pre_tool_use(shaped)
            .expect("the shaped payload validates")
            .expect("Shell is a supported tool");
        assert!(matches!(
            source,
            InputSource::Command(CommandSource::Hook(_))
        ));

        for malformed in [
            "not json at all",
            r#"{"cwd":"/project","sandbox":false}"#,
            r#"{"command":"   ","cwd":"/project"}"#,
            r#"{"command":42}"#,
        ] {
            assert!(
                engine.shape_shell_execution_payload(malformed).is_err(),
                "a payload without a usable command must fail shaping, got one for {malformed:?}"
            );
        }
    }

    /// Pin the full structured workflows denial: the shared PROTECTED_REASON
    /// wording, the guard's pack/pattern attribution, and the exact guarded
    /// path as matched_path.
    fn assert_workflows_denial(result: CheckResult, expected_path: &str) {
        match result {
            CheckResult::Denied {
                reason,
                pack_id,
                pattern_id,
                matched_path,
            } => {
                assert_eq!(pack_id, "github-workflows");
                assert_eq!(pattern_id, "github-workflows-protected");
                assert_eq!(reason, crate::github_workflows::PROTECTED_REASON);
                assert_eq!(
                    matched_path.as_deref(),
                    Some(expected_path),
                    "denial should carry matched_path {expected_path:?}"
                );
            }
            other => {
                panic!("expected a github-workflows denial for {expected_path}, got {other:?}")
            }
        }
    }

    /// Every header form that touches a file must contribute a checked path:
    /// Add, Update, Delete, and both ends of a Move. In particular the move's
    /// source path stays its own entry -- it stops existing after the patch,
    /// so narrowing the entry to the destination would hide it from the
    /// guard.
    #[test]
    fn apply_patch_normalization_extracts_every_touched_path() {
        let patch = "*** Begin Patch\n\
                     *** Add File: docs/notes.md\n\
                     +hello\n\
                     *** Update File: src/app.yaml\n\
                     @@\n\
                     -key: old\n\
                     +key: new\n\
                     *** Delete File: .github/workflows/old-ci.yml\n\
                     *** Update File: .github/workflows/ci.yml\n\
                     *** Move to: .github/workflows/renamed-ci.yml\n\
                     @@\n\
                     -on: push\n\
                     +on: pull_request\n\
                     *** End Patch";

        let sources = normalize_apply_patch(patch).expect("multi-file patch should normalize");

        let paths: Vec<_> = sources.iter().map(|source| source.file_path()).collect();
        assert_eq!(
            paths,
            vec![
                "docs/notes.md",
                "src/app.yaml",
                ".github/workflows/old-ci.yml",
                ".github/workflows/ci.yml",
                ".github/workflows/renamed-ci.yml",
            ]
        );
        // The move destination carries the hunk content added after the
        // move header; the abandoned source path carries none.
        let destination = sources
            .iter()
            .find(|source| source.file_path() == ".github/workflows/renamed-ci.yml")
            .expect("move destination should be extracted");
        assert_eq!(destination.new_content(), "on: pull_request\n");
    }

    /// A patch touching `.github/workflows/**` anywhere among multiple files
    /// is flagged, even though every other file in the same patch -- including
    /// the shared lookalike `src/workflows/foo.yml` -- is ordinary writable
    /// content.
    #[test]
    fn multi_file_apply_patch_flags_a_guarded_file_among_benign_ones() {
        let engine = default_engine();
        let patch = "*** Begin Patch\n\
                     *** Add File: README.md\n\
                     +hello\n\
                     *** Update File: src/workflows/foo.yml\n\
                     @@\n\
                     -key: old\n\
                     +key: new\n\
                     *** Add File: .github/workflows/deploy.yml\n\
                     +on: push\n\
                     *** End Patch";

        let source = Engine::input_source_from_pre_tool_use(apply_patch_input(patch))
            .expect("patch should normalize")
            .expect("patch should produce a checkable input");
        let InputSource::ContentBatch(sources) = source else {
            panic!("multi-file patch should normalize to a batch, got {source:?}");
        };
        assert_eq!(sources.len(), 3);

        assert_workflows_denial(
            engine.evaluate_content_batch(&sources),
            ".github/workflows/deploy.yml",
        );
    }

    /// The same batch shape with no guarded path anywhere must stay allowed:
    /// lookalikes (a `workflows` directory outside `.github`, a
    /// `.github/workflows*` sibling) must not trip the guard.
    #[test]
    fn multi_file_apply_patch_of_only_unguarded_paths_is_allowed() {
        let engine = default_engine();
        let patch = "*** Begin Patch\n\
                     *** Add File: README.md\n\
                     +hello\n\
                     *** Add File: src/workflows/foo.yml\n\
                     +steps: []\n\
                     *** Update File: .github/workflows-extra/other.yml\n\
                     @@\n\
                     -key: old\n\
                     +key: new\n\
                     *** End Patch";

        let source = Engine::input_source_from_pre_tool_use(apply_patch_input(patch))
            .expect("patch should normalize")
            .expect("patch should produce a checkable input");
        let InputSource::ContentBatch(sources) = source else {
            panic!("multi-file patch should normalize to a batch, got {source:?}");
        };

        assert_eq!(
            engine.evaluate_content_batch(&sources),
            CheckResult::Allowed,
            "a patch with no .github/workflows target must stay allowed"
        );
    }

    /// A single-file patch (the shape Codex sends for one file) denies
    /// through the same normalization: one source, evaluated as Content.
    #[test]
    fn single_file_apply_patch_touching_a_guarded_path_is_flagged() {
        let engine = default_engine();
        let patch = "*** Begin Patch\n\
                     *** Update File: .github/workflows/ci.yml\n\
                     @@\n\
                     -on: push\n\
                     +on: pull_request\n\
                     *** End Patch";

        let source = Engine::input_source_from_pre_tool_use(apply_patch_input(patch))
            .expect("patch should normalize")
            .expect("patch should produce a checkable input");
        let InputSource::Content(content) = source else {
            panic!("single-file patch should normalize to one source, got {source:?}");
        };

        assert_workflows_denial(
            engine.evaluate_content(&content),
            ".github/workflows/ci.yml",
        );
    }

    /// A `*** Delete File:` header with no hunks at all is still a touch: the
    /// path is extracted (with empty content) and checked, so deleting a
    /// workflow definition is flagged like editing one.
    #[test]
    fn delete_only_apply_patch_of_a_guarded_file_is_flagged() {
        let engine = default_engine();
        let patch = "*** Begin Patch\n*** Delete File: .github/workflows/ci.yml\n*** End Patch";

        let sources = normalize_apply_patch(patch).expect("delete patch should normalize");
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].file_path(), ".github/workflows/ci.yml");

        assert_workflows_denial(
            engine.evaluate_content_batch(&sources),
            ".github/workflows/ci.yml",
        );
    }

    /// Moving a workflow file to an unguarded path must not smuggle it past
    /// the guard: the move's source path is checked too, so the denial names
    /// the guarded path even though the file that will exist afterwards
    /// (`ci-backup.yml`) is writable.
    #[test]
    fn apply_patch_move_out_of_a_guarded_directory_is_flagged() {
        let engine = default_engine();
        let patch = "*** Begin Patch\n\
                     *** Update File: .github/workflows/ci.yml\n\
                     *** Move to: ci-backup.yml\n\
                     @@\n\
                     -on: push\n\
                     +on: pull_request\n\
                     *** End Patch";

        let sources = normalize_apply_patch(patch).expect("move patch should normalize");
        assert_eq!(sources.len(), 2);

        assert_workflows_denial(
            engine.evaluate_content_batch(&sources),
            ".github/workflows/ci.yml",
        );
    }

    /// The move destination is a real write target as well: moving a file
    /// *into* `.github/workflows/` is flagged on the destination.
    #[test]
    fn apply_patch_move_into_a_guarded_directory_is_flagged() {
        let engine = default_engine();
        let patch = "*** Begin Patch\n\
                     *** Update File: legacy.yml\n\
                     *** Move to: .github/workflows/ci.yml\n\
                     @@\n\
                     -on: push\n\
                     +on: pull_request\n\
                     *** End Patch";

        let sources = normalize_apply_patch(patch).expect("move patch should normalize");
        assert_workflows_denial(
            engine.evaluate_content_batch(&sources),
            ".github/workflows/ci.yml",
        );
    }

    /// A truncated patch -- Begin marker present, End marker lost to a
    /// cut-off generation -- is parsed as far as it goes instead of erroring:
    /// the file header already seen is a real target, so it is checked and
    /// flagged. This is the malformed-input path staying defensive: no panic,
    /// no discarded guarded write.
    #[test]
    fn truncated_apply_patch_is_salvaged_and_guarded_header_still_checked() {
        let engine = default_engine();
        let truncated =
            "*** Begin Patch\n*** Update File: .github/workflows/ci.yml\n@@\n-on: push\n";

        let sources =
            normalize_apply_patch(truncated).expect("truncated patch should salvage its headers");
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].file_path(), ".github/workflows/ci.yml");

        assert_workflows_denial(
            engine.evaluate_content_batch(&sources),
            ".github/workflows/ci.yml",
        );
    }

    /// The benign counterpart: a truncated patch over writable files salvages
    /// cleanly and stays allowed. Together with the guarded variant above this
    /// pins the salvage semantics both ways.
    #[test]
    fn truncated_benign_apply_patch_salvages_without_error() {
        let engine = default_engine();
        let truncated =
            "*** Begin Patch\n*** Update File: deploy/app.yaml\n@@\n-image: app:latest\n";

        let sources =
            normalize_apply_patch(truncated).expect("truncated patch should salvage its headers");
        assert_eq!(sources[0].file_path(), "deploy/app.yaml");

        assert_eq!(
            engine.evaluate_content_batch(&sources),
            CheckResult::Allowed
        );
    }

    /// Input that cannot be parsed as a patch at all stays InvalidInput --
    /// the caller treats that as unmatched and routes it to its fail-open
    /// handling. No panic, and no fabricated match from non-patch text:
    /// garbage, a bare git-style diff (no Begin marker), and a doubled Begin
    /// marker are all rejected without consulting the matcher.
    #[test]
    fn unparseable_apply_patch_input_stays_invalid_input() {
        for fixture in [
            "totally not a patch",
            "--- a/.github/workflows/ci.yml\n+++ b/.github/workflows/ci.yml\n@@\n-on: push\n",
            "*** Begin Patch\n*** Add File: a.yaml\n+x\n*** Begin Patch\n*** End Patch",
        ] {
            let error = normalize_apply_patch(fixture)
                .expect_err("unparseable input should stay InvalidInput");
            assert!(
                matches!(error, PreToolUseError::InvalidInput { ref tool, .. } if tool == "apply_patch"),
                "expected InvalidInput for apply_patch, got {error:?}"
            );
        }
    }

    /// The top-level fail-open boundary must turn an internal pipeline fault
    /// into fail-open, never into a crash or a denial: a stub that panics --
    /// standing in for any unexpected exception in the patch parser or the
    /// path matcher on input they did not anticipate -- collapses to `None`,
    /// which the `icg hook` front-end renders as a plain allow. The same
    /// boundary must pass a healthy stage through untouched, so the fault
    /// handling cannot silently swallow real input.
    #[test]
    fn fail_open_boundary_turns_an_injected_pipeline_fault_into_an_allow() {
        let engine = default_engine();

        let outcome: Option<Option<InputSource>> =
            engine.fail_open_boundary("injected fault", || {
                panic!("injected detection-pipeline fault");
            });
        assert_eq!(
            outcome, None,
            "an internal pipeline fault must fail open to no input, never propagate"
        );

        let healthy: Option<Option<InputSource>> =
            engine.fail_open_boundary("healthy stage", || {
                Engine::input_source_from_pre_tool_use(apply_patch_input(
                    "*** Begin Patch\n*** Add File: notes.md\n+hello\n*** End Patch",
                ))
            });
        assert!(
            healthy.is_some(),
            "a stage that did not fault must pass through the boundary unchanged"
        );
    }

    /// The full fail-open chain for a Write the pipeline cannot process:
    /// unparseable `apply_patch` input through the public conversion boundary
    /// yields `None` -- the value the hook front-end maps to a plain allow --
    /// while a well-formed patch touching a guarded path through the same
    /// boundary still converts and still denies. The boundary swallows
    /// failures only, never real detections.
    #[test]
    fn fail_open_conversion_allows_unparseable_patches_and_keeps_real_detections() {
        let engine = default_engine();

        let unparseable = engine
            .input_source_from_pre_tool_use_fail_open(apply_patch_input("totally not a patch"));
        assert_eq!(
            unparseable, None,
            "unparseable patch input must fail open to the hook's allow path"
        );

        let guarded = engine
            .input_source_from_pre_tool_use_fail_open(apply_patch_input(
                "*** Begin Patch\n*** Add File: .github/workflows/ci.yml\n+on: push\n*** End Patch",
            ))
            .expect("a well-formed patch should still convert under the fail-open boundary");
        let result = match guarded {
            InputSource::Content(content) => engine.evaluate_content(&content),
            other => panic!("expected a single-file Content source, got {other:?}"),
        };
        assert_workflows_denial(result, ".github/workflows/ci.yml");
    }

    /// The evaluation-stage fail-open arm behind `evaluate_content` and
    /// `evaluate_content_batch`: a fault inside content evaluation must never
    /// become the denial of the write it was checking. The detection helpers
    /// on that path are total (the Job/CronJob predicate's totality is pinned
    /// by `malformed_input_never_panics`), so no input faults the real call
    /// site and the engine offers no injection seam -- this drives the exact
    /// composition the boundary uses, `catch_unwind` of a faulting evaluation
    /// routed into [`Engine::guard_failure_result`], and pins both postures:
    /// the default posture lets the write proceed, and only an operator's
    /// fail-closed policy turns the same fault into a denial. A Job manifest
    /// that evaluates normally still denies on merit -- the boundary swallows
    /// faults, never real detections.
    #[test]
    fn content_evaluation_panic_fails_open_unless_a_fail_closed_policy_says_otherwise() {
        // The guard itself is live: a Job manifest write denies on its own
        // pattern attribution, not through any fault path.
        let job = ContentSource::Write {
            file_path: "k8s/job.yaml".to_string(),
            content: "apiVersion: batch/v1\nkind: Job\nmetadata:\n  name: migrate\n".to_string(),
        };
        match default_engine().evaluate_content(&job) {
            CheckResult::Denied {
                pack_id,
                pattern_id,
                ..
            } => {
                assert_eq!(pack_id, crate::job_cronjob_yaml::PACK_ID);
                assert_eq!(pattern_id, crate::job_cronjob_yaml::PATTERN_ID);
            }
            other => panic!("expected a Job/CronJob denial on merit, got {other:?}"),
        }

        // An evaluation that panics instead -- the fault `evaluate_content`'s
        // `catch_unwind` catches -- collapses into the fail-open arm, which
        // allows the write under the default posture.
        let faulting = || -> CheckResult {
            panic!("injected content-evaluation fault");
        };
        let routed = match catch_unwind(AssertUnwindSafe(faulting)) {
            Ok(result) => result,
            Err(_) => default_engine().guard_failure_result("content evaluation panicked"),
        };
        assert_eq!(
            routed,
            CheckResult::Allowed,
            "a panicking content evaluation must allow the write, never deny it"
        );

        // The same fault denies only under an operator's fail-closed policy,
        // and then with the pinned guard-crash attribution -- never with a
        // Job/CronJob denial, so a fault cannot masquerade as a rule match.
        let denied = match catch_unwind(AssertUnwindSafe(faulting)) {
            Ok(result) => result,
            Err(_) => default_engine()
                .with_fail_closed(true)
                .guard_failure_result("content evaluation panicked"),
        };
        match denied {
            CheckResult::Denied {
                reason,
                pack_id,
                pattern_id,
                matched_path,
            } => {
                assert_eq!(pack_id, "fail-closed");
                assert_eq!(pattern_id, "guard-crash");
                // The content arm's own wording -- "operations", not the
                // command arms' "commands".
                assert_eq!(
                    reason,
                    "Guard crash in fail-closed mode - rejecting all operations"
                );
                // The guard-crash denial is not a rule match either: like the
                // Job/CronJob denial it must never be mistaken for, it carries
                // no matched_path.
                assert_eq!(
                    matched_path, None,
                    "a guard-crash denial must not carry matched_path"
                );
            }
            other => panic!("expected the fail-closed guard-crash denial, got {other:?}"),
        }
    }

    #[test]
    fn test_evaluate_content_safe_pattern_matches() {
        let mut engine = default_engine();

        let pack = crate::rule_pack::Pack {
            id: "storage-class".to_string(),
            tool_keywords: vec![],
            applies_to: vec!["*.yaml".to_string()],
            safe_patterns: vec![crate::rule_pack::Pattern {
                id: "safe-sata".to_string(),
                check: crate::rule_pack::Check::ContentRegex {
                    regex: "storageClassName: sata".to_string(),
                },
            }],
            guarded_patterns: vec![],
        };

        engine.load_pack(pack).unwrap();

        let source = ContentSource::Write {
            file_path: "/path/to/file.yaml".to_string(),
            content: "storageClassName: sata".to_string(),
        };

        let result = engine.evaluate_content(&source);
        assert_eq!(result, CheckResult::Allowed);
    }

    #[test]
    fn test_evaluate_content_guarded_pattern_deny() {
        let mut engine = default_engine();

        let pack = crate::rule_pack::Pack {
            id: "storage-class".to_string(),
            tool_keywords: vec![],
            applies_to: vec!["*.yaml".to_string()],
            safe_patterns: vec![],
            guarded_patterns: vec![crate::rule_pack::GuardedPattern {
                id: "ssd-storage-class".to_string(),
                enabled: true,
                check: crate::rule_pack::Check::ContentRegex {
                    regex: "storageClassName: ssd".to_string(),
                },
                tier: crate::rule_pack::Tier::Tier1,
                severity: crate::rule_pack::Severity::Critical,
                explanation: "SSD storage is prohibited".to_string(),
                redirect: crate::rule_pack::Redirect {
                    channel: crate::rule_pack::Channel::Deny,
                    reason_template: "Never use ssd storage class".to_string(),
                    rewrite_template: None,
                },
                destructive: true,
            }],
        };

        engine.load_pack(pack).unwrap();

        let source = ContentSource::Write {
            file_path: "/path/to/file.yaml".to_string(),
            content: "storageClassName: ssd".to_string(),
        };

        let result = engine.evaluate_content(&source);

        match result {
            CheckResult::Denied {
                reason,
                pack_id,
                pattern_id,
                ..
            } => {
                assert_eq!(pack_id, "storage-class");
                assert_eq!(pattern_id, "ssd-storage-class");
                assert!(reason.contains("ssd storage"));
            }
            _ => panic!("Expected Denied result, got {:?}", result),
        }
    }

    #[test]
    fn test_evaluate_content_edit_operation() {
        let mut engine = default_engine();

        let pack = crate::rule_pack::Pack {
            id: "image-tag".to_string(),
            tool_keywords: vec![],
            applies_to: vec!["*.yaml".to_string()],
            safe_patterns: vec![],
            guarded_patterns: vec![crate::rule_pack::GuardedPattern {
                id: "latest-image-tag".to_string(),
                enabled: true,
                check: crate::rule_pack::Check::ContentRegex {
                    regex: "image: .*:latest".to_string(),
                },
                tier: crate::rule_pack::Tier::Tier1,
                severity: crate::rule_pack::Severity::Critical,
                explanation: "Latest tag is ambiguous".to_string(),
                redirect: crate::rule_pack::Redirect {
                    channel: crate::rule_pack::Channel::Deny,
                    reason_template: "Never use :latest image tags".to_string(),
                    rewrite_template: None,
                },
                destructive: true,
            }],
        };

        engine.load_pack(pack).unwrap();

        // Test Edit operation - should check new_content
        let source = ContentSource::Edit {
            file_path: "/path/to/deployment.yaml".to_string(),
            old_content: "image: nginx:1.19".to_string(),
            new_content: "image: nginx:latest".to_string(),
        };

        let result = engine.evaluate_content(&source);

        match result {
            CheckResult::Denied {
                pack_id,
                pattern_id,
                ..
            } => {
                assert_eq!(pack_id, "image-tag");
                assert_eq!(pattern_id, "latest-image-tag");
            }
            _ => panic!(
                "Expected Denied result for edit with :latest, got {:?}",
                result
            ),
        }
    }

    #[test]
    fn test_evaluate_content_applies_to_filters_by_file_extension() {
        let mut engine = default_engine();

        let yaml_pack = crate::rule_pack::Pack {
            id: "storage-class".to_string(),
            tool_keywords: vec![],
            applies_to: vec!["*.yaml".to_string()],
            safe_patterns: vec![],
            guarded_patterns: vec![crate::rule_pack::GuardedPattern {
                id: "ssd-storage".to_string(),
                enabled: true,
                check: crate::rule_pack::Check::ContentRegex {
                    regex: "storageClassName: ssd".to_string(),
                },
                tier: crate::rule_pack::Tier::Tier1,
                severity: crate::rule_pack::Severity::Critical,
                explanation: "SSD prohibited".to_string(),
                redirect: crate::rule_pack::Redirect {
                    channel: crate::rule_pack::Channel::Deny,
                    reason_template: "No SSD".to_string(),
                    rewrite_template: None,
                },
                destructive: true,
            }],
        };

        let markdown_pack = crate::rule_pack::Pack {
            id: "markdown".to_string(),
            tool_keywords: vec![],
            applies_to: vec!["*.md".to_string()],
            safe_patterns: vec![],
            guarded_patterns: vec![crate::rule_pack::GuardedPattern {
                id: "todo-in-doc".to_string(),
                enabled: true,
                check: crate::rule_pack::Check::ContentRegex {
                    regex: "TODO:".to_string(),
                },
                tier: crate::rule_pack::Tier::Tier1,
                severity: crate::rule_pack::Severity::Medium,
                explanation: "TODOs should be tracked elsewhere".to_string(),
                redirect: crate::rule_pack::Redirect {
                    channel: crate::rule_pack::Channel::Deny,
                    reason_template: "No TODOs in docs".to_string(),
                    rewrite_template: None,
                },
                destructive: false,
            }],
        };

        engine.load_pack(yaml_pack).unwrap();
        engine.load_pack(markdown_pack).unwrap();

        // YAML file should match storage-class pack
        let yaml_source = ContentSource::Write {
            file_path: "/path/to/config.yaml".to_string(),
            content: "storageClassName: ssd".to_string(),
        };

        let yaml_result = engine.evaluate_content(&yaml_source);
        assert!(
            matches!(yaml_result, CheckResult::Denied { pack_id, .. } if pack_id == "storage-class")
        );

        // Markdown file should match markdown pack
        let md_source = ContentSource::Write {
            file_path: "/path/to/doc.md".to_string(),
            content: "# TODO: implement this".to_string(),
        };

        let md_result = engine.evaluate_content(&md_source);
        assert!(matches!(md_result, CheckResult::Denied { pack_id, .. } if pack_id == "markdown"));
    }

    #[test]
    fn test_evaluate_content_multiple_packs_match_same_file() {
        let mut engine = default_engine();

        let storage_class_pack = crate::rule_pack::Pack {
            id: "storage-class".to_string(),
            tool_keywords: vec![],
            applies_to: vec!["*.yaml".to_string()],
            safe_patterns: vec![],
            guarded_patterns: vec![crate::rule_pack::GuardedPattern {
                id: "ssd-storage".to_string(),
                enabled: true,
                check: crate::rule_pack::Check::ContentRegex {
                    regex: "storageClassName: ssd".to_string(),
                },
                tier: crate::rule_pack::Tier::Tier1,
                severity: crate::rule_pack::Severity::Critical,
                explanation: "SSD prohibited".to_string(),
                redirect: crate::rule_pack::Redirect {
                    channel: crate::rule_pack::Channel::Deny,
                    reason_template: "No SSD".to_string(),
                    rewrite_template: None,
                },
                destructive: true,
            }],
        };

        let image_tag_pack = crate::rule_pack::Pack {
            id: "image-tag".to_string(),
            tool_keywords: vec![],
            applies_to: vec!["*.yaml".to_string()],
            safe_patterns: vec![],
            guarded_patterns: vec![crate::rule_pack::GuardedPattern {
                id: "latest-tag".to_string(),
                enabled: true,
                check: crate::rule_pack::Check::ContentRegex {
                    regex: "image: .*:latest".to_string(),
                },
                tier: crate::rule_pack::Tier::Tier1,
                severity: crate::rule_pack::Severity::Critical,
                explanation: "Latest tag prohibited".to_string(),
                redirect: crate::rule_pack::Redirect {
                    channel: crate::rule_pack::Channel::Deny,
                    reason_template: "No :latest".to_string(),
                    rewrite_template: None,
                },
                destructive: true,
            }],
        };

        engine.load_pack(storage_class_pack).unwrap();
        engine.load_pack(image_tag_pack).unwrap();

        // Content that triggers both packs - should return the first deny
        let source = ContentSource::Write {
            file_path: "/path/to/deployment.yaml".to_string(),
            content: "storageClassName: ssd\nimage: nginx:latest".to_string(),
        };

        let result = engine.evaluate_content(&source);
        assert!(matches!(result, CheckResult::Denied { .. }));
    }

    #[test]
    fn test_evaluate_content_safe_pattern_skips_guarded_patterns() {
        let mut engine = default_engine();

        let pack = crate::rule_pack::Pack {
            id: "storage-class".to_string(),
            tool_keywords: vec![],
            applies_to: vec!["*.yaml".to_string()],
            safe_patterns: vec![crate::rule_pack::Pattern {
                id: "sata-is-safe".to_string(),
                check: crate::rule_pack::Check::ContentRegex {
                    regex: "storageClassName: sata".to_string(),
                },
            }],
            guarded_patterns: vec![crate::rule_pack::GuardedPattern {
                id: "any-storage-class".to_string(),
                enabled: true,
                check: crate::rule_pack::Check::ContentRegex {
                    regex: "storageClassName:".to_string(),
                },
                tier: crate::rule_pack::Tier::Tier1,
                severity: crate::rule_pack::Severity::Critical,
                explanation: "Should deny all storage classes".to_string(),
                redirect: crate::rule_pack::Redirect {
                    channel: crate::rule_pack::Channel::Deny,
                    reason_template: "No storage classes allowed".to_string(),
                    rewrite_template: None,
                },
                destructive: true,
            }],
        };

        engine.load_pack(pack).unwrap();

        // Content matches safe pattern - should skip guarded patterns
        let source = ContentSource::Write {
            file_path: "/path/to/config.yaml".to_string(),
            content: "storageClassName: sata".to_string(),
        };

        let result = engine.evaluate_content(&source);
        assert_eq!(result, CheckResult::Allowed);
    }

    #[test]
    fn test_unconditional_pack_scans_entire_command() {
        // Test that packs with empty tool_keywords scan the entire raw command string
        // This is the secrets path: catches patterns regardless of executable
        let mut engine = default_engine();

        // Create a secrets-style pack with no tool_keywords
        let secrets_pack = crate::rule_pack::Pack {
            id: "secrets".to_string(),
            tool_keywords: vec![], // Empty means unconditional whole-command scan
            applies_to: vec![],
            safe_patterns: vec![],
            guarded_patterns: vec![crate::rule_pack::GuardedPattern {
                id: "test-token-pattern".to_string(),
                enabled: true,
                check: crate::rule_pack::Check::CommandRegex {
                    regex: "TEST_TOKEN_[0-9]+".to_string(),
                },
                tier: crate::rule_pack::Tier::Tier1,
                severity: crate::rule_pack::Severity::Critical,
                explanation: "Test credential pattern".to_string(),
                redirect: crate::rule_pack::Redirect {
                    channel: crate::rule_pack::Channel::Deny,
                    reason_template: "Test credential detected".to_string(),
                    rewrite_template: None,
                },
                destructive: true,
            }],
        };

        engine.load_pack(secrets_pack).unwrap();

        // Test the canonical example: echo "TEST_TOKEN_..." >> file
        // This has no guarded executable to basename-match, only secrets should catch it
        let source = CommandSource::Hook("echo \"TEST_TOKEN_12345\" >> /tmp/file".to_string());
        let result = engine.evaluate_command(&source);

        match result {
            CheckResult::Denied {
                pack_id,
                pattern_id,
                ..
            } => {
                assert_eq!(pack_id, "secrets");
                assert_eq!(pattern_id, "test-token-pattern");
            }
            _ => panic!(
                "Expected Denied result for secrets in command, got {:?}",
                result
            ),
        }
    }

    #[test]
    fn test_unconditional_pack_runs_alongside_basename_dispatch() {
        // Test that unconditional packs and basename-dispatched packs both run
        let mut engine = default_engine();

        // Unconditional secrets pack
        let secrets_pack = crate::rule_pack::Pack {
            id: "secrets".to_string(),
            tool_keywords: vec![], // Empty = unconditional
            applies_to: vec![],
            safe_patterns: vec![],
            guarded_patterns: vec![crate::rule_pack::GuardedPattern {
                id: "test-credential".to_string(),
                enabled: true,
                check: crate::rule_pack::Check::CommandRegex {
                    regex: "TEST_CRED_[A-Z]+".to_string(),
                },
                tier: crate::rule_pack::Tier::Tier1,
                severity: crate::rule_pack::Severity::Critical,
                explanation: "Test credential pattern".to_string(),
                redirect: crate::rule_pack::Redirect {
                    channel: crate::rule_pack::Channel::Deny,
                    reason_template: "Test credential detected".to_string(),
                    rewrite_template: None,
                },
                destructive: true,
            }],
        };

        // Basename-dispatched vault pack
        let vault_pack = crate::rule_pack::Pack {
            id: "vault".to_string(),
            tool_keywords: vec!["vault".to_string()], // Has tool_keywords = basename dispatch
            applies_to: vec![],
            safe_patterns: vec![],
            guarded_patterns: vec![crate::rule_pack::GuardedPattern {
                id: "vault-kv-destroy".to_string(),
                enabled: true,
                check: crate::rule_pack::Check::CommandRegex {
                    regex: "vault kv destroy".to_string(),
                },
                tier: crate::rule_pack::Tier::Tier1,
                severity: crate::rule_pack::Severity::Critical,
                explanation: "Destructive".to_string(),
                redirect: crate::rule_pack::Redirect {
                    channel: crate::rule_pack::Channel::Deny,
                    reason_template: "Vault destructive operation".to_string(),
                    rewrite_template: None,
                },
                destructive: true,
            }],
        };

        engine.load_pack(secrets_pack).unwrap();
        engine.load_pack(vault_pack).unwrap();

        // Test 1: Secrets fires on echo command (no basename match)
        let echo_source = CommandSource::Hook("echo \"TEST_CRED_ABC\" >> file".to_string());
        let echo_result = engine.evaluate_command(&echo_source);
        assert!(matches!(echo_result, CheckResult::Denied { pack_id, .. } if pack_id == "secrets"));

        // Test 2: Vault fires on vault command (basename match)
        let vault_source = CommandSource::Hook("vault kv destroy secret/foo".to_string());
        let vault_result = engine.evaluate_command(&vault_source);
        assert!(matches!(vault_result, CheckResult::Denied { pack_id, .. } if pack_id == "vault"));

        // Test 3: Both packs can fire in their respective contexts
        let combined_source =
            CommandSource::Hook("vault status; echo \"TEST_CRED_XYZ\"".to_string());
        let combined_result = engine.evaluate_command(&combined_source);
        // Should deny from secrets pack
        assert!(matches!(combined_result, CheckResult::Denied { .. }));
    }

    #[test]
    fn test_unconditional_pack_safe_pattern_skips_guarded() {
        // Test that safe_patterns in unconditional packs suppress guarded_patterns
        let mut engine = default_engine();

        let secrets_pack = crate::rule_pack::Pack {
            id: "secrets".to_string(),
            tool_keywords: vec![], // Unconditional
            applies_to: vec![],
            safe_patterns: vec![crate::rule_pack::Pattern {
                id: "safe-demo".to_string(),
                check: crate::rule_pack::Check::CommandRegex {
                    regex: "echo \"TEST_TOKEN_SAFE\"".to_string(),
                },
            }],
            guarded_patterns: vec![crate::rule_pack::GuardedPattern {
                id: "any-test-token".to_string(),
                enabled: true,
                check: crate::rule_pack::Check::CommandRegex {
                    regex: "TEST_TOKEN_[A-Z0-9]+".to_string(),
                },
                tier: crate::rule_pack::Tier::Tier1,
                severity: crate::rule_pack::Severity::Critical,
                explanation: "Test token pattern".to_string(),
                redirect: crate::rule_pack::Redirect {
                    channel: crate::rule_pack::Channel::Deny,
                    reason_template: "Test token detected".to_string(),
                    rewrite_template: None,
                },
                destructive: true,
            }],
        };

        engine.load_pack(secrets_pack).unwrap();

        // Safe pattern should match, allowing the command
        let safe_source = CommandSource::Hook("echo \"TEST_TOKEN_SAFE\" >> file".to_string());
        let safe_result = engine.evaluate_command(&safe_source);
        assert_eq!(
            safe_result,
            CheckResult::Allowed,
            "safe_pattern should suppress guarded_pattern"
        );

        // Real token pattern should be denied
        let real_source = CommandSource::Hook("echo \"TEST_TOKEN_ABC123\" >> file".to_string());
        let real_result = engine.evaluate_command(&real_source);
        assert!(
            matches!(real_result, CheckResult::Denied { .. }),
            "real token should be denied"
        );
    }

    // Tier 2 state-aware predicate tests

    #[test]
    fn test_requires_flush_first_predicate_denies_without_flush() {
        let temp_dir = tempfile::tempdir().unwrap();
        let state_path = temp_dir.path().join("session-state.json");
        let state_store = std::sync::Arc::new(crate::state_store::StateStore::new(&state_path));

        let mut engine = default_engine().with_state_store(std::sync::Arc::clone(&state_store));

        // Create a misc pack with the requires_flush_first predicate
        let misc_pack = crate::rule_pack::Pack {
            id: "misc".to_string(),
            tool_keywords: vec!["bf".to_string()],
            applies_to: vec![],
            safe_patterns: vec![],
            guarded_patterns: vec![crate::rule_pack::GuardedPattern {
                id: "bf-doctor-repair-before-flush".to_string(),
                enabled: true,
                check: crate::rule_pack::Check::Predicate {
                    predicate_name: "requires_flush_first".to_string(),
                    data: None,
                },
                tier: crate::rule_pack::Tier::Tier2,
                severity: crate::rule_pack::Severity::High,
                explanation: "bf doctor --repair must have flush first".to_string(),
                redirect: crate::rule_pack::Redirect {
                    channel: crate::rule_pack::Channel::Deny,
                    reason_template:
                        "bf doctor --repair requires flush to happen first in this session"
                            .to_string(),
                    rewrite_template: None,
                },
                destructive: false,
            }],
        };

        engine.load_pack(misc_pack).unwrap();

        // Test 1: Without flush, the command should be denied
        let repair_command = CommandSource::Hook("bf doctor --repair".to_string());
        let result = engine.evaluate_command(&repair_command);
        assert!(
            matches!(result, CheckResult::Denied { pattern_id, .. } if pattern_id == "bf-doctor-repair-before-flush"),
            "bf doctor --repair should be denied without flush first"
        );
    }

    #[test]
    fn test_requires_flush_first_predicate_allows_after_flush() {
        let temp_dir = tempfile::tempdir().unwrap();
        let state_path = temp_dir.path().join("session-state.json");
        let state_store = std::sync::Arc::new(crate::state_store::StateStore::new(&state_path));

        // Mark flush as having occurred
        state_store.mark_flush().unwrap();

        let mut engine = default_engine().with_state_store(std::sync::Arc::clone(&state_store));

        // Create a misc pack with the requires_flush_first predicate
        let misc_pack = crate::rule_pack::Pack {
            id: "misc".to_string(),
            tool_keywords: vec!["bf".to_string()],
            applies_to: vec![],
            safe_patterns: vec![],
            guarded_patterns: vec![crate::rule_pack::GuardedPattern {
                id: "bf-doctor-repair-before-flush".to_string(),
                enabled: true,
                check: crate::rule_pack::Check::Predicate {
                    predicate_name: "requires_flush_first".to_string(),
                    data: None,
                },
                tier: crate::rule_pack::Tier::Tier2,
                severity: crate::rule_pack::Severity::High,
                explanation: "bf doctor --repair must have flush first".to_string(),
                redirect: crate::rule_pack::Redirect {
                    channel: crate::rule_pack::Channel::Deny,
                    reason_template:
                        "bf doctor --repair requires flush to happen first in this session"
                            .to_string(),
                    rewrite_template: None,
                },
                destructive: false,
            }],
        };

        engine.load_pack(misc_pack).unwrap();

        // Test: After flush, the command should be allowed
        let repair_command = CommandSource::Hook("bf doctor --repair".to_string());
        let result = engine.evaluate_command(&repair_command);
        assert_eq!(
            result,
            CheckResult::Allowed,
            "bf doctor --repair should be allowed after flush"
        );
    }

    #[test]
    fn test_requires_pull_first_predicate_denies_without_pull() {
        let temp_dir = tempfile::tempdir().unwrap();
        let state_path = temp_dir.path().join("session-state.json");
        let state_store = std::sync::Arc::new(crate::state_store::StateStore::new(&state_path));

        let mut engine = default_engine().with_state_store(std::sync::Arc::clone(&state_store));

        // Create a beads pack with the requires_pull_first predicate
        let beads_pack = crate::rule_pack::Pack {
            id: "beads".to_string(),
            tool_keywords: vec!["bf".to_string()],
            applies_to: vec![],
            safe_patterns: vec![],
            guarded_patterns: vec![crate::rule_pack::GuardedPattern {
                id: "bf-sync-flush-before-pull".to_string(),
                enabled: true,
                check: crate::rule_pack::Check::Predicate {
                    predicate_name: "requires_pull_first".to_string(),
                    data: None,
                },
                tier: crate::rule_pack::Tier::Tier2,
                severity: crate::rule_pack::Severity::High,
                explanation: "bf sync --flush-only must have pull first".to_string(),
                redirect: crate::rule_pack::Redirect {
                    channel: crate::rule_pack::Channel::Deny,
                    reason_template:
                        "bf sync --flush-only requires git pull to happen first in this session"
                            .to_string(),
                    rewrite_template: None,
                },
                destructive: false,
            }],
        };

        engine.load_pack(beads_pack).unwrap();

        // Test: Without pull, the command should be denied
        let flush_command = CommandSource::Hook("bf sync --flush-only".to_string());
        let result = engine.evaluate_command(&flush_command);
        assert!(
            matches!(result, CheckResult::Denied { pattern_id, .. } if pattern_id == "bf-sync-flush-before-pull"),
            "bf sync --flush-only should be denied without pull first"
        );
    }

    #[test]
    fn test_requires_pull_first_predicate_allows_after_pull() {
        let temp_dir = tempfile::tempdir().unwrap();
        let state_path = temp_dir.path().join("session-state.json");
        let state_store = std::sync::Arc::new(crate::state_store::StateStore::new(&state_path));

        // Mark git pull as having occurred
        state_store.mark_git_pull().unwrap();

        let mut engine = default_engine().with_state_store(std::sync::Arc::clone(&state_store));

        // Create a beads pack with the requires_pull_first predicate
        let beads_pack = crate::rule_pack::Pack {
            id: "beads".to_string(),
            tool_keywords: vec!["bf".to_string()],
            applies_to: vec![],
            safe_patterns: vec![],
            guarded_patterns: vec![crate::rule_pack::GuardedPattern {
                id: "bf-sync-flush-before-pull".to_string(),
                enabled: true,
                check: crate::rule_pack::Check::Predicate {
                    predicate_name: "requires_pull_first".to_string(),
                    data: None,
                },
                tier: crate::rule_pack::Tier::Tier2,
                severity: crate::rule_pack::Severity::High,
                explanation: "bf sync --flush-only must have pull first".to_string(),
                redirect: crate::rule_pack::Redirect {
                    channel: crate::rule_pack::Channel::Deny,
                    reason_template:
                        "bf sync --flush-only requires git pull to happen first in this session"
                            .to_string(),
                    rewrite_template: None,
                },
                destructive: false,
            }],
        };

        engine.load_pack(beads_pack).unwrap();

        // Test: After pull, the command should be allowed
        let flush_command = CommandSource::Hook("bf sync --flush-only".to_string());
        let result = engine.evaluate_command(&flush_command);
        assert_eq!(
            result,
            CheckResult::Allowed,
            "bf sync --flush-only should be allowed after pull"
        );
    }

    #[test]
    fn test_unknown_predicate_returns_false_and_allows_command() {
        let temp_dir = tempfile::tempdir().unwrap();
        let state_path = temp_dir.path().join("session-state.json");
        let state_store = std::sync::Arc::new(crate::state_store::StateStore::new(&state_path));

        let mut engine = default_engine().with_state_store(std::sync::Arc::clone(&state_store));

        // Create a pack with an unknown predicate
        let test_pack = crate::rule_pack::Pack {
            id: "test".to_string(),
            tool_keywords: vec!["test".to_string()],
            applies_to: vec![],
            safe_patterns: vec![],
            guarded_patterns: vec![crate::rule_pack::GuardedPattern {
                id: "unknown-predicate-test".to_string(),
                enabled: true,
                check: crate::rule_pack::Check::Predicate {
                    predicate_name: "unknown_predicate_xyz".to_string(),
                    data: None,
                },
                tier: crate::rule_pack::Tier::Tier2,
                severity: crate::rule_pack::Severity::Medium,
                explanation: "Unknown predicate test".to_string(),
                redirect: crate::rule_pack::Redirect {
                    channel: crate::rule_pack::Channel::Deny,
                    reason_template: "Should not fire".to_string(),
                    rewrite_template: None,
                },
                destructive: false,
            }],
        };

        engine.load_pack(test_pack).unwrap();

        // Unknown predicate should return false (no match), allowing the command
        let test_command = CommandSource::Hook("test command".to_string());
        let result = engine.evaluate_command(&test_command);
        assert_eq!(
            result,
            CheckResult::Allowed,
            "unknown predicate should not deny command"
        );
    }

    #[test]
    fn test_predicate_without_state_store_fails_open() {
        // Engine without state store should fail open (allow commands)
        let mut engine = default_engine(); // No state store attached

        // Create a pack with the requires_flush_first predicate
        let misc_pack = crate::rule_pack::Pack {
            id: "misc".to_string(),
            tool_keywords: vec!["bf".to_string()],
            applies_to: vec![],
            safe_patterns: vec![],
            guarded_patterns: vec![crate::rule_pack::GuardedPattern {
                id: "bf-doctor-repair-before-flush".to_string(),
                enabled: true,
                check: crate::rule_pack::Check::Predicate {
                    predicate_name: "requires_flush_first".to_string(),
                    data: None,
                },
                tier: crate::rule_pack::Tier::Tier2,
                severity: crate::rule_pack::Severity::High,
                explanation: "bf doctor --repair must have flush first".to_string(),
                redirect: crate::rule_pack::Redirect {
                    channel: crate::rule_pack::Channel::Deny,
                    reason_template:
                        "bf doctor --repair requires flush to happen first in this session"
                            .to_string(),
                    rewrite_template: None,
                },
                destructive: false,
            }],
        };

        engine.load_pack(misc_pack).unwrap();

        // Without state store, should fail open and allow the command
        let repair_command = CommandSource::Hook("bf doctor --repair".to_string());
        let result = engine.evaluate_command(&repair_command);
        assert_eq!(
            result,
            CheckResult::Allowed,
            "without state store, predicate should fail open and allow"
        );
    }
}
