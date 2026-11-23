//! Process boundaries for the reviewed shell and credential corrections.
//! Submitted command strings are inspected by ICG and never executed.
use serde_json::{json, Value};
use std::io::Write;
use std::process::{Command, Stdio};

fn isolated_icg(support: &std::path::Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_icg"));
    command
        .env("ICG_HEALTH_PATH", support.join("health.json"))
        .env("ICG_TELEMETRY_PATH", support.join("telemetry.json"))
        .env("ICG_STATE_PATH", support.join("state.json"))
        .env("ICG_DENIAL_LOG", support.join("denials.jsonl"));
    command
}

fn hook(pack: &str, command: &str) -> Value {
    let support = tempfile::tempdir().unwrap();
    let mut child = isolated_icg(support.path())
        .args(["hook", "--rule-pack", pack])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            json!({
                "toolName":"Bash", "toolInput":{"command":command}
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn shell_and_credential_decisions_match_check_and_hook_boundaries() {
    let support = tempfile::tempdir().unwrap();
    for (pack, command, denied) in [
        (
            "packs/openbao.json",
            "(bao kv destroy secret/review-test)",
            true,
        ),
        (
            "packs/openbao.json",
            "cat <<EOF\n$(bao kv destroy secret/review-test)\nEOF",
            true,
        ),
        (
            "packs/openbao.json",
            "cat <<'EOF'\n$(bao kv destroy secret/review-test)\nEOF",
            false,
        ),
        (
            "packs/openbao.json",
            "echo '(bao kv destroy secret/review-test)'",
            false,
        ),
        ("packs/git.json", "git credential fill 2>/tmp/errors", true),
        (
            "packs/git.json",
            "git credential fill >/proc/thread-self/fd/2",
            true,
        ),
        (
            "packs/git.json",
            "git credential fill >/proc/12345/fd/2",
            true,
        ),
        ("packs/git.json", "git credential fill >/dev/./stderr", true),
        ("packs/git.json", "git credential fill >/dev//stderr", true),
        (
            "packs/git.json",
            "git credential fill 'TOKEN=$(git credential fill)'",
            true,
        ),
        ("packs/git.json", "git credential fill '>' /tmp/creds", true),
        (
            "packs/git.json",
            "git credential fill 1>&2 2>/tmp/errors",
            true,
        ),
        (
            "packs/git.json",
            "git credential fill 2>/tmp/errors 1>&2",
            false,
        ),
        ("packs/git.json", "git credential fill >/tmp/creds", false),
        ("packs/git.json", "TOKEN=$(git credential fill)", false),
        ("packs/git.json", "echo TOKEN=$(git credential fill)", true),
        (
            "packs/git.json",
            "printf '%s\\n' TOKEN=$(git credential fill)",
            true,
        ),
        (
            "packs/openbao.json",
            "cat <<$'EOF'\ntext\nEOF\nbao kv destroy secret/test",
            true,
        ),
        ("packs/git.json", "TOKEN=$(git credential fill 1>&2)", true),
    ] {
        let output = isolated_icg(support.path())
            .args(["check", "--command", command, "--pack", pack])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "check is inspection-only: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8_lossy(&output.stdout);
        assert_eq!(text.contains("DENIED"), denied, "check {command:?}: {text}");
        let response = hook(pack, command);
        assert_eq!(
            response["hookSpecificOutput"]["permissionDecision"] == "deny",
            denied,
            "hook {command:?}: {response}"
        );
    }
}

#[test]
fn check_rewrite_keeps_cd_and_quoted_metacharacters() {
    let support = tempfile::tempdir().unwrap();
    let output = isolated_icg(support.path())
        .args([
            "check",
            "--pack",
            "packs/git.json",
            "--command",
            "cd /tmp/review && git push --push-option 'a;b' --force origin main",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        text.contains("cd /tmp/review && git push --push-option 'a;b' origin main"),
        "{text}"
    );
}
