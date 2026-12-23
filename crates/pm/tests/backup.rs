//! `pm backup` / `pm backup --restore` / `pm backup status` /
//! `pm backup install-timer` driven through the built binary (AGT-1350),
//! plus the sharded, base64 layout and the in-place migration of a
//! pre-AGT-1378 single-file target (AGT-1378).
//!
//! Every run gets a fresh temp HOME and a cleared environment (same
//! pattern as `tests/cli.rs`), and every "remote" is a local bare repo —
//! nothing here touches the network, a real GitHub repo, or the real
//! `~/Library/LaunchAgents`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::Value;
use tempfile::TempDir;

struct Sandbox {
    home: TempDir,
    ws: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let ws = home.path().join("ws");
        Sandbox { home, ws }
    }

    fn initialized() -> Self {
        let sb = Sandbox::new();
        assert_ok(&sb.run(
            &[
                "init",
                "--prefix",
                "AGT",
                "--preset",
                "saltline",
                "--workspace",
                sb.ws_str(),
            ],
            &[],
        ));
        sb
    }

    fn ws_str(&self) -> &str {
        self.ws.to_str().unwrap()
    }

    fn run(&self, args: &[&str], extra: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_pm"));
        cmd.args(args)
            .env_clear()
            .env("HOME", self.home.path())
            .env("USER", "tester")
            // `pm backup` shells out to `git`; keep PATH so it can find it
            // (everything else about the environment stays cleared/fake).
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .stdin(Stdio::null());
        for (k, v) in extra {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    }

    fn pm(&self, args: &[&str]) -> Output {
        self.run(args, &[])
    }

    /// `pm new --title <title>` against this sandbox's workspace; returns
    /// the created ticket's display id (`AGT-1`).
    fn new_ticket(&self, title: &str) -> String {
        let out = self.pm(&["new", "--title", title]);
        assert_ok(&out);
        stdout(&out).trim().to_string()
    }
}

fn stdout(out: &Output) -> String {
    String::from_utf8(out.stdout.clone()).unwrap()
}

fn stderr(out: &Output) -> String {
    String::from_utf8(out.stderr.clone()).unwrap()
}

fn assert_ok(out: &Output) {
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        stdout(out),
        stderr(out)
    );
}

fn assert_code(out: &Output, code: i32) {
    assert_eq!(
        out.status.code(),
        Some(code),
        "stdout: {}\nstderr: {}",
        stdout(out),
        stderr(out)
    );
}

fn json(out: &Output) -> Value {
    assert_ok(out);
    serde_json::from_str(&stdout(out)).unwrap_or_else(|e| panic!("{e}: {}", stdout(out)))
}

/// A throwaway git command, run directly (not through `pm`) to build the
/// bare "remote" and inspect what `pm backup` pushed to it.
fn git(dir: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env_clear()
        .env("HOME", "/nonexistent") // never touch a real git identity/config
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .output()
        .unwrap()
}

/// A local bare repo standing in for the private GitHub backup repo
/// (README §Decisions A2 / AC4), plus a working clone with it as `origin`
/// — `pm backup` never clones or creates a remote itself (AC1: "push only
/// if a remote is configured"), so the test sets that up the way a human
/// bootstrapping a real target would.
struct RemoteBackup {
    _root: TempDir,
    bare: PathBuf,
    work: PathBuf,
}

impl RemoteBackup {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let bare = root.path().join("bare.git");
        let work = root.path().join("work");
        assert!(
            git(root.path(), &["init", "--quiet", "--bare", "bare.git"])
                .status
                .success()
        );
        std::fs::create_dir_all(&work).unwrap();
        assert!(git(&work, &["init", "--quiet"]).status.success());
        assert!(
            git(&work, &["remote", "add", "origin", bare.to_str().unwrap()])
                .status
                .success()
        );
        RemoteBackup {
            _root: root,
            bare,
            work,
        }
    }

    /// The bare repo's HEAD commit message, or `None` if nothing has been
    /// pushed yet.
    fn last_pushed_message(&self) -> Option<String> {
        let out = git(&self.bare, &["log", "-1", "--pretty=%s"]);
        out.status
            .success()
            .then(|| String::from_utf8(out.stdout).unwrap().trim().to_string())
    }
}

#[test]
fn backup_appends_only_new_ops_commits_and_pushes_when_a_remote_exists() {
    let sb = Sandbox::initialized();
    assert_ok(&sb.pm(&[
        "new",
        "--title",
        "first",
        "--description",
        "# First\n\nBody.",
    ]));
    sb.new_ticket("second");
    let remote = RemoteBackup::new();

    let first = json(&sb.pm(&["backup", "--to", remote.work.to_str().unwrap(), "--json"]));
    assert!(first["ops_appended"].as_u64().unwrap() > 0, "{first}");
    assert_eq!(first["committed"], true);
    assert_eq!(first["pushed"], true);
    assert!(remote.last_pushed_message().is_some(), "nothing was pushed");

    // AGT-1378: the log is sharded under ops/<prefix>/, and byte payloads
    // travel as base64 strings, never JSON arrays of integers.
    assert_eq!(first["shards"], 1, "{first}");
    assert_eq!(first["legacy_migrated"], Value::Null, "{first}");
    assert_eq!(first["warnings"], serde_json::json!([]), "{first}");
    assert!(!remote.work.join("ops/agt.jsonl").exists());
    let jsonl = remote.work.join("ops/agt/000001.jsonl");
    assert!(jsonl.is_file());
    let text = std::fs::read_to_string(&jsonl).unwrap();
    let first_lines = text.lines().count();
    assert_eq!(first_lines as u64, first["ops_appended"].as_u64().unwrap());
    let body_edits: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .filter(|op: &Value| op["kind"] == "body.edit")
        .collect();
    assert!(!body_edits.is_empty(), "{text}");
    for op in &body_edits {
        assert!(op["payload"]["update"].is_string(), "{op}");
    }

    // A second backup with nothing new to say: no new ops, nothing staged,
    // still a healthy (committed: false) run — not an error.
    let second = json(&sb.pm(&["backup", "--to", remote.work.to_str().unwrap(), "--json"]));
    assert_eq!(second["ops_appended"], 0, "{second}");
    assert_eq!(second["committed"], false, "{second}");

    // A third ticket produces exactly one more backup's worth of ops,
    // appended (not rewritten) onto the same file.
    sb.new_ticket("third");
    let third = json(&sb.pm(&["backup", "--to", remote.work.to_str().unwrap(), "--json"]));
    assert!(third["ops_appended"].as_u64().unwrap() > 0, "{third}");
    assert_eq!(third["committed"], true);
    let total_lines = std::fs::read_to_string(&jsonl).unwrap().lines().count();
    assert_eq!(
        total_lines,
        first_lines + third["ops_appended"].as_u64().unwrap() as usize
    );
}

#[test]
fn restore_rebuilds_a_workspace_that_doctor_reports_clean_and_show_matches() {
    let sb = Sandbox::initialized();
    let id = sb.new_ticket("round trips");
    assert_ok(&sb.pm(&["set", &id, "priority=high"]));
    let before = json(&sb.pm(&["show", &id, "--json"]));

    let remote = RemoteBackup::new();
    assert_ok(&sb.pm(&["backup", "--to", remote.work.to_str().unwrap()]));

    // Restore into a *different* sandbox/home, proving restore needs
    // nothing from the original workspace beyond what's in the backup dir.
    let restored = Sandbox::new();
    let out = restored.run(
        &[
            "backup",
            "--restore",
            remote.work.to_str().unwrap(),
            "--workspace",
            restored.ws_str(),
            "--json",
        ],
        &[],
    );
    let report = json(&out);
    assert_eq!(report["prefix"], "AGT");
    assert!(report["ops_replayed"].as_u64().unwrap() > 0, "{report}");

    assert_ok(&restored.pm(&["doctor", "--workspace", restored.ws_str()]));

    let after = json(&restored.pm(&["show", &id, "--workspace", restored.ws_str(), "--json"]));
    assert_eq!(after["title"], before["title"]);
    assert_eq!(after["priority"], before["priority"]);
    assert_eq!(after["id"], before["id"]);
    assert_eq!(after["ulid"], before["ulid"]);

    // Restoring into a directory that is already a workspace refuses
    // rather than silently clobbering it.
    let clobber = restored.run(
        &[
            "backup",
            "--restore",
            remote.work.to_str().unwrap(),
            "--workspace",
            restored.ws_str(),
        ],
        &[],
    );
    assert_code(&clobber, 1);
}

/// AGT-1380: `pm workspace gate-label` changes `workspace.gate_labels`;
/// since AGT-1385 that is a `workspace.set` op in the log *and* part of
/// the `Workspace` snapshot `pm backup` writes, so a gate-label change
/// needs no dedicated backup-side code, only proof it round-trips.
#[test]
fn restore_carries_a_custom_gate_label_over() {
    let sb = Sandbox::initialized();
    sb.new_ticket("anchor");
    assert_ok(&sb.pm(&["workspace", "gate-label", "add", "matt-gated"]));
    let before = json(&sb.pm(&["workspace", "gate-label", "list", "--json"]));
    assert_eq!(
        before["gate_labels"],
        serde_json::json!(["manual", "matt-gated"])
    );

    let remote = RemoteBackup::new();
    assert_ok(&sb.pm(&["backup", "--to", remote.work.to_str().unwrap()]));

    let restored = Sandbox::new();
    assert_ok(&restored.run(
        &[
            "backup",
            "--restore",
            remote.work.to_str().unwrap(),
            "--workspace",
            restored.ws_str(),
        ],
        &[],
    ));
    let after = json(&restored.pm(&[
        "workspace",
        "gate-label",
        "list",
        "--workspace",
        restored.ws_str(),
        "--json",
    ]));
    assert_eq!(after["gate_labels"], before["gate_labels"]);
}

/// AGT-1344: a project's design doc is a `body.edit` op targeting a
/// `doc_id` that lives alongside ticket ops in the same JSONL. Restore
/// must reassign that id before replaying, and replay the op through
/// `Store::commit_any` rather than the ticket-only `Store::commit`
/// (backup.rs's `ConfigSnapshot::project_doc_ids`/`named_doc_ids`) — this
/// proves both halves of that fix, not just that restore doesn't crash.
#[test]
fn restore_preserves_a_projects_design_doc_and_its_edit_history() {
    let sb = Sandbox::initialized();
    assert_ok(&sb.pm(&["project", "new", "proj", "--title", "Proj"]));

    let script = sb.home.path().join("editor.sh");
    std::fs::write(&script, "#!/bin/sh\necho 'design v1' > \"$1\"\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    assert_ok(&sb.run(
        &["project", "edit", "proj"],
        &[("EDITOR", script.to_str().unwrap())],
    ));
    let before = json(&sb.pm(&["project", "show", "proj", "--json"]));
    assert_eq!(before["doc"], "design v1\n");

    let remote = RemoteBackup::new();
    assert_ok(&sb.pm(&["backup", "--to", remote.work.to_str().unwrap()]));

    // AGT-1378: the snapshot carries the doc's id but not its text — the
    // op log has it, and restore replays it back.
    let snapshot: Value = serde_json::from_str(
        &std::fs::read_to_string(remote.work.join("ops/agt.config.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(snapshot["projects"][0]["id"], "proj", "{snapshot}");
    assert_eq!(snapshot["projects"][0]["doc"], "", "{snapshot}");
    assert!(
        snapshot["project_doc_ids"]["proj"].is_string(),
        "{snapshot}"
    );

    let restored = Sandbox::new();
    let out = restored.run(
        &[
            "backup",
            "--restore",
            remote.work.to_str().unwrap(),
            "--workspace",
            restored.ws_str(),
            "--json",
        ],
        &[],
    );
    assert_ok(&out);

    assert_ok(&restored.pm(&["doctor", "--workspace", restored.ws_str()]));
    let after = json(&restored.pm(&[
        "project",
        "show",
        "proj",
        "--workspace",
        restored.ws_str(),
        "--json",
    ]));
    assert_eq!(after["doc"], "design v1\n");

    // The restored doc_id still accepts further edits (proving it's a
    // real, continuing CRDT replica, not just a copied string).
    let script2 = restored.home.path().join("editor2.sh");
    std::fs::write(&script2, "#!/bin/sh\necho 'design v2' > \"$1\"\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script2, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    assert_ok(&restored.run(
        &["project", "edit", "proj", "--workspace", restored.ws_str()],
        &[("EDITOR", script2.to_str().unwrap())],
    ));
    let edited_again = json(&restored.pm(&[
        "project",
        "show",
        "proj",
        "--workspace",
        restored.ws_str(),
        "--json",
    ]));
    assert_eq!(edited_again["doc"], "design v2\n");
}

/// Turns a base64 byte payload at `key` back into the JSON array of
/// integers a pre-AGT-1378 binary wrote.
fn to_legacy_bytes(value: &mut Value, key: &str) {
    let encoded = value[key].as_str().expect("current form is a string");
    let bytes = pm_core::bytes::decode(encoded).unwrap();
    value[key] = Value::Array(bytes.into_iter().map(Value::from).collect());
}

/// Rewrites a freshly written target into the layout a pre-AGT-1378
/// binary produced: one `ops/<prefix>.jsonl` with byte payloads as
/// integer arrays, no shard directory, and every document body's text in
/// the config snapshot. Committed, so the target's git state is exactly
/// what the live backup repo looked like before the upgrade.
fn downgrade_target(work: &Path, doc_text: &str) {
    let shard_dir = work.join("ops/agt");
    let mut lines = Vec::new();
    let mut shards: Vec<PathBuf> = std::fs::read_dir(&shard_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    shards.sort();
    for shard in shards {
        for line in std::fs::read_to_string(&shard).unwrap().lines() {
            let mut op: Value = serde_json::from_str(line).unwrap();
            if op["kind"] == "body.edit" {
                to_legacy_bytes(&mut op["payload"], "update");
            }
            lines.push(op.to_string());
        }
    }
    std::fs::remove_dir_all(&shard_dir).unwrap();
    std::fs::write(work.join("ops/agt.jsonl"), lines.join("\n") + "\n").unwrap();

    let config_path = work.join("ops/agt.config.json");
    let mut snapshot: Value =
        serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
    snapshot["projects"][0]["doc"] = Value::String(doc_text.to_string());
    std::fs::write(
        &config_path,
        serde_json::to_string_pretty(&snapshot).unwrap(),
    )
    .unwrap();

    assert!(git(work, &["add", "-A", "--", "ops/"]).status.success());
    assert!(
        git(
            work,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@localhost",
                "commit",
                "--quiet",
                "-m",
                "legacy layout"
            ]
        )
        .status
        .success()
    );
}

fn restore_into(remote: &RemoteBackup) -> Sandbox {
    let restored = Sandbox::new();
    let out = restored.run(
        &[
            "backup",
            "--restore",
            remote.work.to_str().unwrap(),
            "--workspace",
            restored.ws_str(),
            "--json",
        ],
        &[],
    );
    assert_ok(&out);
    assert_ok(&restored.pm(&["doctor", "--workspace", restored.ws_str()]));
    restored
}

/// AGT-3120: a backup holding values from before they were checked still
/// restores. A marker that is no date is kept and gates nothing; a number
/// out of range is left off, and the workspace can still number tickets.
#[test]
fn a_backup_with_unchecked_marker_and_number_values_still_restores() {
    let sb = Sandbox::initialized();
    assert_ok(&sb.pm(&["new", "--title", "first"]));
    assert_ok(&sb.pm(&["new", "--title", "second"]));
    assert_ok(&sb.pm(&["set", "AGT-1", "parked=2099-01-01"]));
    let remote = RemoteBackup::new();
    assert_ok(&sb.pm(&["backup", "--to", remote.work.to_str().unwrap()]));
    let shard_dir = remote.work.join("ops/agt");
    let mut edited = 0;
    for shard in std::fs::read_dir(&shard_dir).unwrap() {
        let shard = shard.unwrap().path();
        let lines: Vec<String> = std::fs::read_to_string(&shard)
            .unwrap()
            .lines()
            .map(|line| {
                let mut op: Value = serde_json::from_str(line).unwrap();
                if op["payload"]["field"] == "parked" {
                    op["payload"]["value"]["until"] = "Forever".into();
                    edited += 1;
                }
                if op["payload"]["field"] == "number" && op["payload"]["value"] == 2 {
                    op["payload"]["value"] = i64::MAX.into();
                    edited += 1;
                }
                op.to_string()
            })
            .collect();
        std::fs::write(&shard, lines.join("\n") + "\n").unwrap();
    }
    assert_eq!(edited, 2);

    let restored = Sandbox::new();
    let ws = restored.ws_str();
    let out = restored.run(
        &[
            "backup",
            "--restore",
            remote.work.to_str().unwrap(),
            "--workspace",
            ws,
        ],
        &[],
    );
    assert_ok(&out);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("restored without its number"), "{stderr}");
    assert_ok(&restored.pm(&["doctor", "--workspace", ws]));
    let ready = json(&restored.pm(&["ready", "--workspace", ws, "--json"]));
    assert!(ready.to_string().contains("first"), "not parked: {ready}");
    assert_ok(&restored.pm(&["new", "--title", "third", "--workspace", ws]));
    assert_eq!(
        json(&restored.pm(&["show", "AGT-2", "--workspace", ws, "--json"]))["title"],
        "third"
    );
}

/// AGT-1378 AC1/AC3: a backup written before this ticket — one JSONL
/// file, byte arrays, full doc text in the snapshot — still restores; and
/// the first `pm backup` against it migrates it in place to shards
/// without losing, duplicating or reordering an op.
#[test]
fn a_legacy_single_file_backup_restores_and_is_migrated_to_shards_in_place() {
    let sb = Sandbox::initialized();
    assert_ok(&sb.pm(&["project", "new", "proj", "--title", "Proj"]));
    let script = sb.home.path().join("editor.sh");
    std::fs::write(&script, "#!/bin/sh\necho 'design v1' > \"$1\"\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    assert_ok(&sb.run(
        &["project", "edit", "proj"],
        &[("EDITOR", script.to_str().unwrap())],
    ));
    assert_ok(&sb.pm(&[
        "new",
        "--title",
        "first",
        "--project",
        "proj",
        "--description",
        "# First\n\nA body with **markdown** and unicode: héllo — 你好.",
    ]));
    let first_show = json(&sb.pm(&["show", "AGT-1", "--json"]));

    let remote = RemoteBackup::new();
    let initial = json(&sb.pm(&["backup", "--to", remote.work.to_str().unwrap(), "--json"]));
    let initial_ops = initial["ops_appended"].as_u64().unwrap();
    downgrade_target(&remote.work, "design v1\n");
    let legacy = remote.work.join("ops/agt.jsonl");
    assert!(legacy.is_file());
    assert!(!remote.work.join("ops/agt").exists());
    assert!(
        std::fs::read_to_string(&legacy)
            .unwrap()
            .contains("\"update\":["),
        "the fixture must carry the legacy array spelling"
    );

    // (1) The legacy layout restores as-is.
    let from_legacy = restore_into(&remote);
    let show = json(&from_legacy.pm(&[
        "show",
        "AGT-1",
        "--workspace",
        from_legacy.ws_str(),
        "--json",
    ]));
    assert_eq!(show["description"], first_show["description"]);
    assert_eq!(show["title"], first_show["title"]);
    let proj = json(&from_legacy.pm(&[
        "project",
        "show",
        "proj",
        "--workspace",
        from_legacy.ws_str(),
        "--json",
    ]));
    assert_eq!(proj["doc"], "design v1\n");

    // (2) The next backup migrates the target in place and appends the
    // new ops after the migrated ones.
    sb.new_ticket("second");
    let migrated = json(&sb.pm(&["backup", "--to", remote.work.to_str().unwrap(), "--json"]));
    assert_eq!(migrated["legacy_migrated"], initial_ops, "{migrated}");
    assert!(migrated["ops_appended"].as_u64().unwrap() > 0, "{migrated}");
    assert_eq!(migrated["shards"], 1, "{migrated}");
    assert_eq!(migrated["committed"], true, "{migrated}");
    assert!(
        !legacy.exists(),
        "the legacy file is removed in the same commit"
    );
    let shard = remote.work.join("ops/agt/000001.jsonl");
    let text = std::fs::read_to_string(&shard).unwrap();
    assert_eq!(
        text.lines().count() as u64,
        initial_ops + migrated["ops_appended"].as_u64().unwrap(),
        "every legacy op once, then the new ones"
    );
    assert!(
        !text.contains("\"update\":["),
        "migrated lines are re-encoded"
    );
    let status = git(&remote.work, &["status", "--porcelain"]);
    assert_eq!(
        String::from_utf8(status.stdout).unwrap().trim(),
        "",
        "nothing left unstaged"
    );
    assert_eq!(
        remote.last_pushed_message().as_deref(),
        Some(
            format!(
                "pm backup: {} op(s) through seq {} (AGT)",
                migrated["ops_appended"], migrated["last_seq"]
            )
            .as_str()
        )
    );

    // (3) And the migrated target restores to the same tickets plus the
    // new one; a third backup is a plain no-op append.
    let from_shards = restore_into(&remote);
    let show = json(&from_shards.pm(&[
        "show",
        "AGT-1",
        "--workspace",
        from_shards.ws_str(),
        "--json",
    ]));
    assert_eq!(show["description"], first_show["description"]);
    let second = json(&from_shards.pm(&[
        "show",
        "AGT-2",
        "--workspace",
        from_shards.ws_str(),
        "--json",
    ]));
    assert_eq!(second["title"], "second");
    let again = json(&sb.pm(&["backup", "--to", remote.work.to_str().unwrap(), "--json"]));
    assert_eq!(again["ops_appended"], 0, "{again}");
    assert_eq!(again["legacy_migrated"], Value::Null, "{again}");
}

/// AGT-1378 AC3: any single file over 50 MB is called out by `pm backup
/// status` (and by `pm backup`), without turning a fresh backup
/// unhealthy.
#[test]
fn status_lists_files_and_warns_above_50_mb() {
    let sb = Sandbox::initialized();
    sb.new_ticket("t");
    let remote = RemoteBackup::new();
    assert_ok(&sb.pm(&["backup", "--to", remote.work.to_str().unwrap()]));

    let clean = json(&sb.pm(&[
        "backup",
        "status",
        "--to",
        remote.work.to_str().unwrap(),
        "--json",
    ]));
    let paths: Vec<&str> = clean["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap())
        .collect();
    assert_eq!(
        paths,
        ["ops/agt.config.json", "ops/agt/000001.jsonl"],
        "{clean}"
    );
    assert_eq!(clean["warnings"], serde_json::json!([]), "{clean}");

    // A shard that has somehow grown past the threshold.
    let big = remote.work.join("ops/agt/000002.jsonl");
    std::fs::write(&big, vec![b'x'; 51 * 1024 * 1024]).unwrap();
    let out = sb.pm(&[
        "backup",
        "status",
        "--to",
        remote.work.to_str().unwrap(),
        "--json",
    ]);
    let warned = json(&out);
    assert_eq!(warned["healthy"], true, "{warned}");
    let warnings = warned["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{warned}");
    let warning = warnings[0].as_str().unwrap();
    assert!(
        warning.starts_with("ops/agt/000002.jsonl is 51.0 MB, over the 50 MB"),
        "{warning}"
    );
    assert!(warning.contains("100 MB"), "{warning}");

    let human = sb.pm(&["backup", "status", "--to", remote.work.to_str().unwrap()]);
    assert_ok(&human);
    assert!(
        stdout(&human).contains("warning:      ops/agt/000002.jsonl is 51.0 MB"),
        "{}",
        stdout(&human)
    );
}

#[test]
fn status_is_unhealthy_before_the_first_backup_and_healthy_right_after() {
    let sb = Sandbox::initialized();
    sb.new_ticket("t");
    let remote = RemoteBackup::new();

    let before = sb.pm(&["backup", "status", "--to", remote.work.to_str().unwrap()]);
    assert_code(&before, 1);

    assert_ok(&sb.pm(&["backup", "--to", remote.work.to_str().unwrap()]));

    let after = json(&sb.pm(&[
        "backup",
        "status",
        "--to",
        remote.work.to_str().unwrap(),
        "--json",
    ]));
    assert_eq!(after["healthy"], true, "{after}");
    assert!(after["last_success"].is_string(), "{after}");
}

#[test]
fn install_timer_to_a_custom_dir_never_loads_into_the_real_launchd() {
    let sb = Sandbox::initialized();
    let timer_dir = tempfile::tempdir().unwrap();

    let out = sb.pm(&[
        "backup",
        "install-timer",
        "--dir",
        timer_dir.path().to_str().unwrap(),
        "--no-load",
        "--json",
    ]);
    let report = json(&out);
    assert_eq!(report["loaded"], false, "{report}");

    let plist_path = PathBuf::from(report["plist"].as_str().unwrap());
    assert!(plist_path.starts_with(timer_dir.path()));
    let plist = std::fs::read_to_string(&plist_path).unwrap();
    assert!(plist.contains("com.openthink.pm-backup"));
    assert!(plist.contains("<string>backup</string>"));
    assert!(plist.contains(sb.ws_str()));
    assert!(plist.contains(env!("CARGO_BIN_EXE_pm")));
    assert!(plist.contains("<integer>3600</integer>"));
}

/// The op count of a sandbox's workspace, straight from its database.
fn op_count(sb: &Sandbox) -> i64 {
    let conn = rusqlite::Connection::open(sb.ws.join("pm.sqlite")).unwrap();
    conn.query_row("SELECT COUNT(*) FROM ops", [], |r| r.get(0))
        .unwrap()
}

/// Rewrites every shard under `work` without its config ops — what a
/// backup written before AGT-1385 looks like: the workspace and projects
/// only in `ops/<prefix>.config.json`.
fn strip_config_ops(work: &Path) -> usize {
    let mut stripped = 0;
    for entry in std::fs::read_dir(work.join("ops").join("agt")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "jsonl") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let kept: Vec<&str> = text
            .lines()
            .filter(|line| {
                let op: Value = serde_json::from_str(line).unwrap();
                let kind = op["kind"].as_str().unwrap();
                let config = matches!(
                    kind,
                    "workspace.set"
                        | "state.upsert"
                        | "actor.upsert"
                        | "project.create"
                        | "project.set"
                        | "project.delete"
                        | "project.doc_add"
                );
                stripped += usize::from(config);
                !config
            })
            .collect();
        std::fs::write(&path, format!("{}\n", kept.join("\n"))).unwrap();
    }
    stripped
}

/// A workspace with a custom gate label, a project with a repo and a
/// parent, a project created and deleted again, and one ticket.
fn configured() -> (Sandbox, String) {
    let sb = Sandbox::initialized();
    assert_ok(&sb.pm(&["workspace", "gate-label", "add", "matt-gated"]));
    assert_ok(&sb.pm(&[
        "project",
        "new",
        "pm",
        "--title",
        "pm",
        "--repo",
        "OpenThinkAi/pm",
    ]));
    assert_ok(&sb.pm(&[
        "project", "new", "pm-hub", "--title", "pm hub", "--parent", "pm",
    ]));
    assert_ok(&sb.pm(&["project", "new", "scratch", "--title", "scratch"]));
    assert_ok(&sb.pm(&["project", "delete", "scratch"]));
    let out = sb.pm(&["new", "--title", "configured", "--project", "pm-hub"]);
    assert_ok(&out);
    (sb, stdout(&out).trim().to_string())
}

fn assert_configured(restored: &Sandbox, id: &str) {
    let ws = restored.ws_str();
    let labels = json(&restored.pm(&[
        "workspace",
        "gate-label",
        "list",
        "--workspace",
        ws,
        "--json",
    ]));
    assert_eq!(
        labels["gate_labels"],
        serde_json::json!(["manual", "matt-gated"])
    );
    let projects = json(&restored.pm(&["project", "list", "--workspace", ws, "--json"]));
    let ids: Vec<&str> = projects["projects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["pm", "pm-hub"], "the deleted project stays deleted");
    let hub = json(&restored.pm(&["project", "show", "pm-hub", "--workspace", ws, "--json"]));
    assert_eq!(hub["parent"], "pm");
    let pm = json(&restored.pm(&["project", "show", "pm", "--workspace", ws, "--json"]));
    assert_eq!(pm["repos"], serde_json::json!(["OpenThinkAi/pm"]));
    let ticket = json(&restored.pm(&["show", id, "--workspace", ws, "--json"]));
    assert_eq!(ticket["project"], "pm-hub");
}

/// AGT-1385 AC3, the migrated case: the log carries the config ops, so
/// restore replays them (first) and the snapshot adds nothing — the
/// restored log is the backed-up log, op for op.
#[test]
fn restore_of_a_migrated_backup_replays_config_ops_and_adds_none() {
    let (sb, id) = configured();
    let remote = RemoteBackup::new();
    assert_ok(&sb.pm(&["backup", "--to", remote.work.to_str().unwrap()]));

    let restored = restore_into(&remote);
    assert_eq!(op_count(&restored), op_count(&sb));
    assert_configured(&restored, &id);
    assert_ok(&restored.pm(&["doctor", "--rebuild", "--workspace", restored.ws_str()]));
}

/// AGT-1385 AC3, the pre-migration case: a backup whose log has no config
/// ops restores from the snapshot alone — `init_workspace` / `put_project`
/// synthesize the ops the log lacks — and comes out doctor-clean.
#[test]
fn restore_of_a_pre_agt_1385_backup_synthesizes_config_ops_from_the_snapshot() {
    let (sb, id) = configured();
    let remote = RemoteBackup::new();
    assert_ok(&sb.pm(&["backup", "--to", remote.work.to_str().unwrap()]));
    let stripped = strip_config_ops(&remote.work);
    assert!(stripped > 0);

    let restored = restore_into(&remote);
    assert_configured(&restored, &id);
    assert_ok(&restored.pm(&["doctor", "--rebuild", "--workspace", restored.ws_str()]));
    // The deleted project's ops were stripped with the rest, so it is
    // simply never created; everything else is synthesized once.
    assert!(op_count(&restored) < op_count(&sb));
}

/// Rewrites every shard under `work` the way a backup written before
/// AGT-1413 looks: no `project.doc_add` ops and no `doc_id` on a
/// `project.create` — document ids only in the snapshot.
fn strip_doc_identity(work: &Path) -> usize {
    let mut stripped = 0;
    for entry in std::fs::read_dir(work.join("ops").join("agt")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "jsonl") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let mut kept = Vec::new();
        for line in text.lines() {
            let mut op: Value = serde_json::from_str(line).unwrap();
            match op["kind"].as_str().unwrap() {
                "project.doc_add" => {
                    stripped += 1;
                    continue;
                }
                "project.create" => {
                    let payload = op["payload"].as_object_mut().unwrap();
                    stripped += usize::from(payload.remove("doc_id").is_some());
                }
                _ => {}
            }
            kept.push(serde_json::to_string(&op).unwrap());
        }
        std::fs::write(&path, format!("{}\n", kept.join("\n"))).unwrap();
    }
    stripped
}

/// AGT-1413: a backup written before document identity was op-carried
/// restores its documents onto the ids its snapshot lists (so the log's
/// `body.edit` ops find them), binding them with ops, and comes out
/// doctor-clean — with every document's text exactly once.
#[test]
fn restore_of_a_pre_agt_1413_backup_binds_documents_from_the_snapshot() {
    let (sb, id) = configured();
    let script = sb.home.path().join("editor.sh");
    std::fs::write(&script, "#!/bin/sh\necho 'the design' > \"$1\"\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    assert_ok(&sb.run(
        &["project", "edit", "pm"],
        &[("EDITOR", script.to_str().unwrap())],
    ));
    let notes = sb.home.path().join("notes.md");
    std::fs::write(&notes, "some notes\n").unwrap();
    assert_ok(&sb.pm(&[
        "project",
        "doc",
        "add",
        "pm",
        "notes",
        "--from-file",
        notes.to_str().unwrap(),
    ]));
    let before = json(&sb.pm(&["project", "show", "pm", "--json"]));

    let remote = RemoteBackup::new();
    assert_ok(&sb.pm(&["backup", "--to", remote.work.to_str().unwrap()]));
    assert!(strip_doc_identity(&remote.work) > 0);

    let restored = restore_into(&remote);
    assert_configured(&restored, &id);
    let ws = restored.ws_str();
    let after = json(&restored.pm(&["project", "show", "pm", "--workspace", ws, "--json"]));
    assert_eq!(after, before);
    assert_eq!(after["doc"], "the design\n");
    assert_eq!(after["documents"]["notes"], "some notes\n");
    let log = json(&restored.pm(&["log", "--workspace", ws, "--json"]));
    let rebound = log
        .as_array()
        .unwrap()
        .iter()
        .filter(|op| op["kind"] == "project.doc_add")
        .count();
    assert_eq!(rebound, 3, "pm's and pm-hub's design docs, and notes");
    assert_ok(&restored.pm(&["doctor", "--rebuild", "--workspace", ws]));
}

/// Shards and the config snapshot are owner-only, the directories
/// `pm backup` creates are 0700, a shard an older binary left
/// world-readable is narrowed, and git still commits and pushes as before
/// (AGT-2434).
#[cfg(unix)]
#[test]
fn backup_files_are_owner_only_and_git_still_works() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let sb = Sandbox::initialized();
    sb.new_ticket("first");

    // A target pm creates itself.
    let fresh = tempfile::tempdir().unwrap();
    let target = fresh.path().join("backup");
    let out = json(&sb.pm(&["backup", "--to", target.to_str().unwrap(), "--json"]));
    assert_eq!(out["committed"], true, "{out}");
    for dir in [&target, &target.join("ops"), &target.join("ops/agt")] {
        assert_eq!(mode(dir), 0o700, "{}", dir.display());
    }
    for file in ["ops/agt/000001.jsonl", "ops/agt.config.json"] {
        assert_eq!(mode(&target.join(file)), 0o600, "{file}");
    }
    let clean = git(&target, &["status", "--porcelain"]);
    assert!(clean.status.success());
    assert_eq!(stdout(&clean), "", "the backup left changes behind");

    // A shard and snapshot left 0644 by an older binary are narrowed,
    // and the next backup still commits and pushes.
    let remote = RemoteBackup::new();
    let first = json(&sb.pm(&["backup", "--to", remote.work.to_str().unwrap(), "--json"]));
    assert_eq!(first["pushed"], true, "{first}");
    let shard = remote.work.join("ops/agt/000001.jsonl");
    let config = remote.work.join("ops/agt.config.json");
    for file in [&shard, &config] {
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    sb.new_ticket("second");
    let second = json(&sb.pm(&["backup", "--to", remote.work.to_str().unwrap(), "--json"]));
    assert_eq!(second["committed"], true, "{second}");
    assert_eq!(second["pushed"], true, "{second}");
    assert_eq!(mode(&shard), 0o600);
    assert_eq!(mode(&config), 0o600);
    let clean = git(&remote.work, &["status", "--porcelain"]);
    assert_eq!(stdout(&clean), "", "the backup left changes behind");
    // Git stores the files as plain 100644 blobs either way.
    let tree = stdout(&git(&remote.work, &["ls-tree", "-r", "HEAD"]));
    assert!(tree.lines().all(|l| l.starts_with("100644 ")), "{tree}");
}

/// AGT-2427: after `pm redact`, the next `pm backup` erases the redacted
/// ops' text from the shards already written (the commit no longer holds
/// it; older commits do, which is the documented manual history rewrite),
/// and a restore comes back redacted.
#[test]
fn backup_erases_redacted_text_from_its_shards_and_restores_redacted() {
    const SECRET: &str = "hunter2-secret";
    let sb = Sandbox::initialized();
    let id = sb.new_ticket(&format!("title {SECRET}"));
    assert_ok(&sb.pm(&["comment", &id, &format!("comment {SECRET}")]));
    let remote = RemoteBackup::new();
    let work = remote.work.to_str().unwrap();
    assert_ok(&sb.pm(&["backup", "--to", work]));
    let shard = remote.work.join("ops/agt/000001.jsonl");
    let before = std::fs::read_to_string(&shard).unwrap();
    assert!(before.contains(SECRET));

    assert_ok(&sb.pm(&["redact", &id, "--all"]));
    let out = sb.pm(&["backup", "--to", work]);
    assert_ok(&out);
    assert!(stderr(&out).contains("git history"), "{}", stderr(&out));
    let after = std::fs::read_to_string(&shard).unwrap();
    assert!(!after.contains(SECRET), "{after}");
    // Every other line is untouched, and one line was appended (the redact).
    assert_eq!(after.lines().count(), before.lines().count() + 1);
    let changed = before
        .lines()
        .zip(after.lines())
        .filter(|(a, b)| a != b)
        .count();
    assert_eq!(changed, 2, "the create's title and the comment");
    // The commit's tree is clean; the history before it is not.
    let head = git(&remote.work, &["show", "HEAD:ops/agt/000001.jsonl"]);
    assert!(!String::from_utf8_lossy(&head.stdout).contains(SECRET));
    let prev = git(&remote.work, &["show", "HEAD~1:ops/agt/000001.jsonl"]);
    assert!(String::from_utf8_lossy(&prev.stdout).contains(SECRET));

    let restored = Sandbox::new();
    assert_ok(&restored.run(
        &[
            "backup",
            "--restore",
            work,
            "--workspace",
            restored.ws_str(),
        ],
        &[],
    ));
    assert_ok(&restored.pm(&["doctor", "--workspace", restored.ws_str()]));
    let shown = json(&restored.pm(&["show", &id, "--workspace", restored.ws_str(), "--json"]));
    assert_eq!(shown["title"], "[redacted]");
    assert_eq!(shown["comments"][0]["body"], "[redacted]");
}

/// AGT-3120: a restore creates the workspace directory (and any parent)
/// owner-only, as `pm init` does.
#[cfg(unix)]
#[test]
fn restore_creates_an_owner_only_workspace_directory() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let sb = Sandbox::initialized();
    sb.new_ticket("first");
    let remote = RemoteBackup::new();
    let work = remote.work.to_str().unwrap();
    assert_ok(&sb.pm(&["backup", "--to", work]));

    let parent = sb.home.path().join("restored");
    let ws = parent.join("ws");
    let args = ["backup", "--restore", work, "--workspace"];
    assert_ok(&sb.pm(&[&args[..], &[ws.to_str().unwrap()]].concat()));
    assert_eq!(mode(&parent), 0o700);
    assert_eq!(mode(&ws), 0o700);
    assert_eq!(mode(&ws.join("pm.sqlite")), 0o600);
}

/// AGT-3120: the push goes to the branch's upstream, else `origin`, else
/// the only remote; never to whichever is listed first.
#[test]
fn backup_picks_its_remote_deliberately() {
    let sb = Sandbox::initialized();
    sb.new_ticket("first");
    let remote = RemoteBackup::new();
    let work = remote.work.to_str().unwrap().to_string();
    let git_ok = |args: &[&str]| {
        let out = git(&remote.work, args);
        assert_ok(&out);
        stdout(&out).trim().to_string()
    };
    let backup = || sb.pm(&["backup", "--to", &work, "--json"]);
    // `another` sorts, and is listed, before `origin`.
    let other = remote._root.path().join("other.git");
    let other = other.to_str().unwrap();
    git_ok(&["init", "--quiet", "--bare", other]);
    git_ok(&["remote", "add", "another", other]);
    assert_eq!(json(&backup())["remote"], "origin");

    let key = format!(
        "branch.{}.remote",
        git_ok(&["symbolic-ref", "--short", "HEAD"])
    );
    git_ok(&["config", &key, "another"]);
    sb.new_ticket("second");
    let second = json(&backup());
    assert_eq!(second["remote"], "another");

    // An upstream that is not a remote, or several remotes with nothing to
    // choose by, stops before anything is written.
    let head = git_ok(&["rev-parse", "HEAD"]);
    sb.new_ticket("third");
    git_ok(&["config", &key, "gone"]);
    let out = backup();
    assert_code(&out, 1);
    assert!(stderr(&out).contains("'gone'"), "{}", stderr(&out));
    git_ok(&["config", "--unset", &key]);
    git_ok(&["remote", "rename", "origin", "mirror"]);
    // `remote rename` moves branch config along; drop any it wrote.
    let _ = git(&remote.work, &["config", "--unset", &key]);
    let out = backup();
    assert_code(&out, 1);
    assert!(
        stderr(&out).contains("several remotes (another, mirror)")
            && stderr(&out).contains(&format!("config {key} <remote>")),
        "{}",
        stderr(&out)
    );
    assert_eq!(git_ok(&["rev-parse", "HEAD"]), head);
    assert_eq!(git_ok(&["status", "--porcelain"]), "");

    git_ok(&["remote", "remove", "another"]);
    let v = json(&backup());
    assert_eq!(v["remote"], "mirror");
    assert_eq!(v["pushed"], true);
    // The refused runs recorded nothing: "third" is still to be backed up.
    assert_eq!(v["ops_appended"], second["ops_appended"], "{v}");
}
