//! Run the real installer and binary in a disposable checkout. Only privilege
//! checks/ownership and Cargo's already-built artifact lookup are substituted;
//! no sudo, live settings, or live policy/cache directories are used.
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use tempfile::{Builder, TempDir};

fn executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}
fn succeeded(output: Output) -> Output {
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}
struct Fixture {
    _temp: TempDir,
    root: PathBuf,
    checkout: PathBuf,
    tools: PathBuf,
    prefix: PathBuf,
    config: PathBuf,
    cache: PathBuf,
    wrappers: PathBuf,
    settings: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let scratch = Path::new("/home/coding/scratch");
        fs::create_dir_all(scratch).unwrap();
        let temp = Builder::new()
            .prefix("icg installer ' $() ; \" ")
            .tempdir_in(scratch)
            .unwrap();
        let root = temp.path().to_path_buf();
        let checkout = root.join("checkout");
        let tools = root.join("fake build tools");
        for path in [
            checkout.join("packs"),
            checkout.join("build/release"),
            tools.clone(),
        ] {
            fs::create_dir_all(path).unwrap();
        }
        fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("install.sh"),
            checkout.join("install.sh"),
        )
        .unwrap();
        symlink(
            env!("CARGO_BIN_EXE_icg"),
            checkout.join("build/release/icg"),
        )
        .unwrap();
        fs::write(checkout.join("packs/custom.json"), serde_json::to_vec(&json!({
            "id": "installer-custom", "tool_keywords": ["bao", "icg-install-probe"],
            "applies_to": [], "safe_patterns": [], "guarded_patterns": [{
                "id": "custom-denial", "enabled": true,
                "check": {"type": "command_regex", "regex": "(?:bao kv destroy|icg-install-probe forbidden)"},
                "tier": "tier1", "severity": "Critical", "explanation": "Installer canary",
                "redirect": {"channel": "deny", "reason_template": "Use the safe probe or restore a backup instead.", "rewrite_template": null},
                "destructive": true
            }]
        })).unwrap()).unwrap();
        executable(
            &tools.join("id"),
            "#!/bin/sh\ncase \"$1\" in -u) echo 0;; -un|-gn) echo root;; *) exit 1;; esac\n",
        );
        executable(
            &tools.join("install"),
            r#"#!/usr/bin/env python3
import os, subprocess, sys
args = iter(sys.argv[1:])
kept = []
for arg in args:
    if arg in ('-o', '-g'):
        next(args)
    else:
        kept.append(arg)
sys.exit(subprocess.call([os.environ['ICG_INSTALL_TEST_REAL_INSTALL'], *kept]))
"#,
        );
        executable(
            &tools.join("cargo"),
            r#"#!/usr/bin/env python3
import json, os, sys
if sys.argv[1] == 'metadata':
    print(json.dumps({'target_directory': os.path.join(os.getcwd(), 'build')}))
elif sys.argv[1] != 'build':
    sys.exit(1)
"#,
        );
        Self {
            prefix: root.join("my tools"),
            config: root.join("custom policy"),
            cache: root.join("agent cache"),
            wrappers: root.join("wrappers"),
            settings: root.join("settings.json"),
            _temp: temp,
            root,
            checkout,
            tools,
        }
    }
    fn installer(&self, practice: bool, uninstall: bool) -> Output {
        let mut cmd = Command::new("bash");
        cmd.arg(self.checkout.join("install.sh"))
            .arg("--from-checkout")
            .args([
                "--prefix",
                self.prefix.to_str().unwrap(),
                "--config-dir",
                self.config.to_str().unwrap(),
                "--cache-dir",
                self.cache.to_str().unwrap(),
                "--wrapper-dir",
                self.wrappers.to_str().unwrap(),
                "--settings",
                self.settings.to_str().unwrap(),
                "--agent-user",
                "root",
            ])
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    self.tools.display(),
                    std::env::var("PATH").unwrap()
                ),
            )
            .env("TMPDIR", &self.root)
            .env(
                "ICG_INSTALL_TEST_REAL_INSTALL",
                String::from_utf8(
                    succeeded(
                        Command::new("sh")
                            .args(["-c", "command -v install"])
                            .output()
                            .unwrap(),
                    )
                    .stdout,
                )
                .unwrap()
                .trim(),
            )
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("SUDO_USER")
            .env_remove("ICG_PRACTICE")
            .current_dir(&self.checkout);
        if practice {
            cmd.arg("--practice");
        }
        if uninstall {
            cmd.arg("--uninstall");
        }
        cmd.output().unwrap()
    }
    fn settings(&self) -> Value {
        serde_json::from_slice(&fs::read(&self.settings).unwrap()).unwrap()
    }
    fn hook_command(&self) -> String {
        let data = self.settings();
        let commands: Vec<_> = data["hooks"]["PreToolUse"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|block| block["hooks"].as_array().unwrap())
            .filter_map(|entry| entry["command"].as_str())
            .filter(|command| command.starts_with("env ICG_RULE_PACK="))
            .collect();
        assert_eq!(commands.len(), 1, "exactly one installer hook: {data}");
        commands[0].to_string()
    }
    fn probe(&self, command: &str, input: &str) -> Value {
        let unused = self.root.join("ambient sink must stay absent");
        let mut child = Command::new("/bin/sh")
            .args(["-c", command])
            .env("ICG_RULE_PACK", self.root.join("missing ambient packs"))
            .env("ICG_DENIAL_LOG", &unused)
            .env("ICG_HEALTH_PATH", &unused)
            .env("ICG_TELEMETRY_PATH", &unused)
            .env("ICG_STATE_PATH", &unused)
            .env_remove("ICG_PRACTICE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .current_dir(&self.root)
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(
                serde_json::to_string(
                    &json!({"tool_name": "Bash", "tool_input": {"command": input}}),
                )
                .unwrap()
                .as_bytes(),
            )
            .unwrap();
        let result = succeeded(child.wait_with_output().unwrap());
        assert!(
            !unused.exists(),
            "serialized invocation must override ambient sinks"
        );
        serde_json::from_slice(&result.stdout).unwrap()
    }
}

#[test]
fn custom_paths_survive_registration_transitions_and_uninstall() {
    let f = Fixture::new();
    // Legacy paths with whitespace must already be shell-quoted to be a valid
    // old invocation; use Python's shell quoting just as a harness would.
    let quoted = succeeded(
        Command::new("python3")
            .args([
                "-c",
                "import shlex,sys; print(shlex.quote(sys.argv[1]))",
                f.prefix.join("icg").to_str().unwrap(),
            ])
            .output()
            .unwrap(),
    );
    let legacy = format!("{} hook", String::from_utf8(quoted.stdout).unwrap().trim());
    let unrelated =
        json!({"type": "command", "command": "echo 'icg hook --practice'", "timeout": 7});
    fs::write(&f.settings, serde_json::to_vec(&json!({"theme": "kept", "hooks": {"PostToolUse": [{"hooks": [unrelated.clone()]}], "PreToolUse": [
        {"matcher": "Bash|Write|Edit", "hooks": [{"type":"command", "command":legacy}, unrelated.clone()]},
        {"matcher": "Bash", "hooks": [{"type":"command", "command":format!("{legacy} --practice")}]}
    ]}})).unwrap()).unwrap();
    for practice in [false, true, true, false, false] {
        let before = fs::read(&f.settings).unwrap();
        let installed = succeeded(f.installer(practice, false));
        assert!(String::from_utf8_lossy(&installed.stdout)
            .contains("the exact registered invocation behaves as configured"));
        assert_eq!(
            fs::read(f.settings.with_extension("json.icg-backup")).unwrap(),
            before
        );
        let command = f.hook_command();
        let result = f.probe(&command, "icg-install-probe forbidden");
        assert_eq!(
            result["hookSpecificOutput"]["permissionDecision"],
            if practice { "allow" } else { "deny" },
            "{result}"
        );
        assert_eq!(
            result.to_string().contains("ICG PRACTICE MODE ACTIVE"),
            practice
        );
        let safe = f.probe(&command, "git status");
        assert_eq!(safe["hookSpecificOutput"]["permissionDecision"], "allow");
        assert_eq!(f.settings()["theme"], "kept");
        assert_eq!(
            f.settings()["hooks"]["PostToolUse"][0]["hooks"][0],
            unrelated
        );
        let all = f.settings().to_string();
        assert!(all.contains("echo 'icg hook --practice'"));
        let denials = fs::read_to_string(f.cache.join("denials.jsonl")).unwrap();
        assert!(denials.contains("installer-custom") && denials.contains("custom-denial"));
        for file in ["telemetry.json", "health-state.json", "session-state.json"] {
            assert!(f.cache.join(file).exists(), "custom runtime sink {file}");
        }
    }
    // The custom-layout wrapper must retain the same policy without a caller
    // supplying environment overrides. Denial must prevent the real tool.
    let real_tools = f.root.join("real tools");
    fs::create_dir_all(&real_tools).unwrap();
    executable(
        &real_tools.join("icg-install-probe"),
        "#!/bin/sh\nprintf 'real tool: %s\\n' \"$*\"\n",
    );
    let wrapper = |arg: &str, directory: &Path| {
        Command::new(f.wrappers.join("icg-install-probe"))
            .arg(arg)
            .env(
                "PATH",
                format!(
                    "{}:{}:{}",
                    directory.display(),
                    real_tools.display(),
                    std::env::var("PATH").unwrap()
                ),
            )
            .env_remove("ICG_PRACTICE")
            .output()
            .unwrap()
    };
    let denied = wrapper("forbidden", &f.wrappers);
    assert!(!denied.status.success());
    assert!(!String::from_utf8_lossy(&denied.stdout).contains("real tool:"));
    for directory in [&f.wrappers, &f.wrappers.canonicalize().unwrap()] {
        assert!(
            String::from_utf8_lossy(&succeeded(wrapper("safe", directory)).stdout)
                .contains("real tool: safe")
        );
    }
    let before = fs::read(&f.settings).unwrap();
    succeeded(f.installer(false, true));
    assert_eq!(
        fs::read(f.settings.with_extension("json.icg-backup")).unwrap(),
        before
    );
    assert!(!f.prefix.join("icg").exists());
    assert!(!f.config.join("icg-wrapper").exists());
    assert!(!f.wrappers.join("icg-install-probe").exists());
    assert!(
        f.cache.join("denials.jsonl").exists(),
        "uninstall retains history"
    );
    let data = f.settings();
    let entries: Vec<_> = data["hooks"]["PreToolUse"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|block| block["hooks"].as_array().unwrap())
        .collect();
    assert_eq!(entries, vec![&unrelated]);
    succeeded(f.installer(false, true));
    assert_eq!(
        f.settings(),
        data,
        "repeated uninstall preserves unrelated settings"
    );
}

#[test]
fn defaults_are_unchanged_and_cache_cannot_contain_policy() {
    let f = Fixture::new();
    let output = succeeded(
        Command::new("bash")
            .arg(f.checkout.join("install.sh"))
            .args(["--from-checkout", "--dry-run", "--agent-user", "root"])
            .env(
                "PATH",
                format!("{}:{}", f.tools.display(), std::env::var("PATH").unwrap()),
            )
            .env_remove("SUDO_USER")
            .output()
            .unwrap(),
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    for path in ["/usr/local/bin/icg", "/etc/icg/packs", "/var/cache/icg"] {
        assert!(
            stdout.contains(path),
            "default layout includes {path}: {stdout}"
        );
    }
    assert!(!f.settings.exists(), "dry run must not register a hook");

    let output = Command::new("bash")
        .arg(f.checkout.join("install.sh"))
        .args([
            "--dry-run",
            "--cache-dir",
            f.root.to_str().unwrap(),
            "--config-dir",
            f.config.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("must not overlap"));
    assert!(
        !f.config.exists(),
        "invalid trust boundary rejected before installation"
    );
}
