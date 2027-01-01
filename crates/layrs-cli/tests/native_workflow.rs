mod command;

use command::*;
use serde_json::Value;
use std::{
    fs,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

struct Checkout(TempDir);
impl Checkout {
    fn new() -> Self {
        Self(TempDir::new("cli-native"))
    }
    fn run(&self, args: &[&str]) -> Value {
        self.run_env(args, &[])
    }
    fn conflicted(&self, args: &[&str]) -> Value {
        conflicted(&mut layrs(&self.0, args))
    }
    fn run_env(&self, args: &[&str], environment: &[(&str, &str)]) -> Value {
        let mut command = layrs(&self.0, args);
        outcome(command.envs(environment.iter().copied()), true)
    }
}

#[cfg(windows)]
#[test]
fn a_merge_refuses_a_lens_host_with_another_digest() {
    let checkout = Checkout::new();
    fs::write(checkout.0.join("code.ts"), b"a\nb\nc\n").unwrap();
    checkout.run(&["init", "Sandbox"]);
    checkout.run(&["layer", "create", "topic"]);
    fs::write(checkout.0.join("code.ts"), b"A\nb\nc\n").unwrap();
    checkout.run(&["step"]);
    checkout.run(&["layer", "use", "topic"]);
    fs::write(checkout.0.join("code.ts"), b"a\nb\nC\n").unwrap();
    checkout.run(&["step"]);
    checkout.run(&["layer", "use", "main"]);
    let worker = std::path::PathBuf::from(env!("CARGO_BIN_EXE_layrs"))
        .parent()
        .unwrap()
        .join("layrs-lens-worker.exe");
    let digest =
        layrs_lens_sdk::sha256_digest(&fs::read(&worker).expect("build layrs-lens-worker first"));
    let before = checkout.run(&["status"]);
    let refused = Command::new(env!("CARGO_BIN_EXE_layrs"))
        .current_dir(&checkout.0)
        .args(["weave", "topic", "--into", "main"])
        .env("LAYRS_LENS_WORKER", &worker)
        .env(
            "LAYRS_LENS_WORKER_SHA256",
            format!("sha256:{}", "0".repeat(64)),
        )
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert_eq!(before, checkout.run(&["status"]));
    let merged = checkout.run_env(
        &["weave", "topic", "--into", "main"],
        &[
            ("LAYRS_LENS_WORKER", worker.to_str().unwrap()),
            ("LAYRS_LENS_WORKER_SHA256", &digest),
        ],
    );
    assert_eq!(merged["weave"]["materialized"], true);
    assert_eq!(fs::read(checkout.0.join("code.ts")).unwrap(), b"A\nb\nC\n");
}

/// Two lines too far apart for one block, and an end without a line feed.
fn two_blocks(first: &str, last: &str) -> Vec<u8> {
    format!("{first}\r\n1\r\n2\r\n3\r\n4\r\n{last}\r\nend").into_bytes()
}

#[test]
fn cli_resolve_block_guards_preview_and_preserves_manual_fragment_across_commands() {
    let checkout = Checkout::new();
    fs::write(checkout.0.join("code.ts"), two_blocks("zero", "zero")).unwrap();
    checkout.run(&["init", "Blocks"]);
    checkout.run(&["layer", "create", "topic"]);
    fs::write(checkout.0.join("code.ts"), two_blocks("A", "A")).unwrap();
    checkout.run(&["step"]);
    checkout.run(&["layer", "use", "topic"]);
    fs::write(checkout.0.join("code.ts"), two_blocks("B", "B")).unwrap();
    checkout.run(&["step"]);
    checkout.run(&["layer", "use", "main"]);
    checkout.conflicted(&["weave", "topic", "--into", "main"]);
    let docs = checkout.run(&["weave", "conflicts"]);
    let doc = &docs["conflicts"][0]["document"];
    let conflict = doc["conflictId"].as_str().unwrap();
    let block = doc["blocks"][0]["blockId"].as_str().unwrap();
    let term = doc["blocks"][0]["baseValues"][0]["termId"]
        .as_str()
        .unwrap();
    let manual = checkout.0.parent().unwrap().join(format!(
        "layrs-block-edit-{}-{}.txt",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::write(&manual, "manuel 🦀\r\n").unwrap();
    let file = manual.to_str().unwrap();
    let preview = checkout.run(&[
        "resolve-block",
        conflict,
        block,
        "--file",
        file,
        "--sources",
        term,
        "--layer",
        "main",
        "--preview",
    ]);
    let op = preview["expectedOperation"].as_str().unwrap();
    let step = preview["expectedStep"].as_str().unwrap();
    let before = checkout.run(&["status"]);
    fs::write(&manual, "different preview").unwrap();
    let refused = Command::new(env!("CARGO_BIN_EXE_layrs"))
        .current_dir(&checkout.0)
        .args([
            "resolve-block",
            conflict,
            block,
            "--file",
            file,
            "--sources",
            term,
            "--expected-operation",
            op,
            "--expected-step",
            step,
        ])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert_eq!(checkout.run(&["status"]), before);
    fs::write(&manual, "manuel 🦀\r\n").unwrap();
    let partial = checkout.run(&[
        "resolve-block",
        conflict,
        block,
        "--file",
        file,
        "--sources",
        term,
        "--expected-operation",
        op,
        "--expected-step",
        step,
    ]);
    assert_eq!(partial["resolution"]["materialized"], false);
    assert_eq!(
        fs::read(checkout.0.join("code.ts")).unwrap(),
        two_blocks("A", "A")
    );
    let docs = checkout.run(&["weave", "conflicts"]);
    let doc = &docs["conflicts"][0]["document"];
    assert_eq!(doc["resolutionState"], "partial");
    let conflict = doc["conflictId"].as_str().unwrap();
    let block = doc["blocks"][1]["blockId"].as_str().unwrap();
    let term = doc["blocks"][1]["baseValues"][0]["termId"]
        .as_str()
        .unwrap();
    let human = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_layrs"))
            .current_dir(&checkout.0)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    };
    let listed = human(&["weave", "conflicts"]);
    let blocks = listed.lines().filter_map(|l| l.strip_prefix("  block  "));
    assert_eq!(blocks.collect::<Vec<_>>(), [block]);
    let names = |line: &str| {
        Some(
            line.strip_prefix("  side  ")?
                .rsplit_once("  ")?
                .1
                .to_owned(),
        )
    };
    let mut names: Vec<_> = listed.lines().filter_map(names).collect();
    names.sort_unstable();
    assert_eq!(names, ["(main)", "(topic)"]);
    let marked = human(&["conflict-variant", conflict, "--layer", "main"]);
    // The same text goes to a new file, never over another one or in the folder.
    let save = |file| {
        let layer = ["--layer", "main"];
        [["conflict-variant", conflict], ["--output", file], layer].concat()
    };
    outcome(&mut layrs(&checkout.0, &save(file)), false);
    outcome(&mut layrs(&checkout.0, &save("draft")), false);
    assert!(!checkout.0.join("draft").exists());
    fs::remove_file(&manual).unwrap();
    checkout.run(&save(file));
    assert_eq!(fs::read_to_string(&manual).unwrap(), marked);
    // The version of this folder is the first.
    let open = "<<<<<<< main\r\nA\r\n=======\r\nB\r\n>>>>>>> topic";
    let mut lines = [open, "manuel 🦀"];
    if marked.starts_with("manuel") {
        lines.reverse();
    }
    let [first, last] = lines;
    assert_eq!(marked.as_bytes(), two_blocks(first, last));
    let done = checkout.run(&["resolve-block", conflict, block, "--term", term]);
    assert_eq!(done["resolution"]["materialized"], true);
    let bytes = fs::read(checkout.0.join("code.ts")).unwrap();
    assert!(bytes == two_blocks("manuel 🦀", "zero") || bytes == two_blocks("zero", "manuel 🦀"));
    fs::remove_file(manual).unwrap();
}

/// Which of them the merge took it from is not recorded.
#[test]
fn a_side_that_two_layers_made_alike_has_the_name_of_its_step() {
    let checkout = Checkout::new();
    let file = checkout.0.join("file");
    fs::write(&file, b"start\n").unwrap();
    checkout.run(&["init", "names"]);
    let change = |layer: &str, text: &str| {
        checkout.run(&["layer", "use", layer]);
        fs::write(&file, text).unwrap();
        checkout.run(&["step"])
    };
    checkout.run(&["layer", "create", "early"]);
    checkout.run(&["layer", "use", "early"]);
    // Made from it, before the change.
    checkout.run(&["layer", "create", "late"]);
    let same = change("early", "same\n");
    change("main", "other\n");
    let last_marker = |layer: &str| {
        checkout.conflicted(&["weave", layer, "--into", "main"]);
        let list = checkout.run(&["weave", "conflicts"]);
        let conflict = list["conflicts"][0]["conflictId"].as_str().unwrap();
        let shown = checkout.run(&["conflict-variant", conflict, "--layer", "main"]);
        let text = shown["text"].as_str().unwrap().to_owned();
        text.lines().last().unwrap().to_owned()
    };
    assert_eq!(last_marker("early"), ">>>>>>> early");
    checkout.run(&["undo"]);
    assert_eq!(change("late", "same\n")["stepId"], same["stepId"]);
    checkout.run(&["layer", "use", "main"]);
    let step = &same["stepId"].as_str().unwrap()[7..19];
    assert_eq!(last_marker("late"), format!(">>>>>>> Step {step}"));
}

/// The Step that chose is no longer the last one of its Layer: the history is read.
#[test]
fn a_file_deleted_again_is_in_a_conflict_that_says_who_deleted_it() {
    let checkout = Checkout::new();
    let file = checkout.0.join("file");
    let layer = |name: &str, from: &str| {
        checkout.run(&["layer", "use", from]);
        checkout.run(&["layer", "create", name]);
        checkout.run(&["layer", "use", name]);
    };
    fs::write(&file, "text").unwrap();
    checkout.run(&["init", "Crossed"]);
    for name in ["one", "other"] {
        layer(name, "main");
        fs::remove_file(&file).unwrap();
        fs::write(checkout.0.join(name), name).unwrap();
        checkout.run(&["step"]);
    }
    layer("back", "one");
    fs::write(&file, "text").unwrap();
    checkout.run(&["step"]);
    layer("again", "back");
    fs::remove_file(&file).unwrap();
    checkout.run(&["step"]);
    checkout.run(&["weave", "other"]);
    fs::write(checkout.0.join("later"), "later").unwrap();
    checkout.run(&["step"]);

    layer("all", "one");
    checkout.run(&["weave", "other"]);
    checkout.run(&["weave", "back"]);
    assert!(file.exists());
    checkout.conflicted(&["weave", "again"]);
    let mut command = Command::new(env!("CARGO_BIN_EXE_layrs"));
    let listed = command
        .current_dir(&checkout.0)
        .args(["weave", "conflicts"]);
    let listed = String::from_utf8(listed.output().unwrap().stdout).unwrap();
    let deleted: Vec<_> = listed
        .lines()
        .filter(|line| line.contains("deleted"))
        .collect();
    let [side] = deleted[..] else {
        panic!("{listed}");
    };
    assert!(side.ends_with("  deleted file  (again)"), "{listed}");
}

#[test]
fn a_conflict_of_a_file_and_a_folder_tells_them_apart_and_takes_either() {
    let checkout = Checkout::new();
    let path = checkout.0.join("path");
    fs::create_dir(&path).unwrap();
    fs::write(path.join("inside"), "0").unwrap();
    checkout.run(&["init", "Mixed"]);
    checkout.run(&["layer", "create", "topic"]);
    fs::write(path.join("inside"), "1").unwrap();
    checkout.run(&["step"]);
    checkout.run(&["layer", "use", "topic"]);
    fs::remove_dir_all(&path).unwrap();
    fs::write(&path, "file").unwrap();
    checkout.run(&["step"]);
    checkout.run(&["layer", "use", "main"]);
    checkout.conflicted(&["weave", "topic"]);
    let mut command = Command::new(env!("CARGO_BIN_EXE_layrs"));
    let listed = command
        .current_dir(&checkout.0)
        .args(["weave", "conflicts"]);
    let listed = String::from_utf8(listed.output().unwrap().stdout).unwrap();
    let side = |name: &str| listed.lines().find(|line| line.ends_with(name));
    assert!(side("  a folder  (main)").is_some(), "{listed}");
    let side = side("  (topic)").unwrap();
    assert!(!side.contains("a folder"), "{listed}");
    assert!(listed.contains("`layrs resolve-file "), "{listed}");

    let conflicts = checkout.run(&["weave", "conflicts"]);
    let id = conflicts["conflicts"][0]["conflictId"].as_str().unwrap();
    let outside = Checkout::new();
    let kept = outside.0.join("kept");
    fs::write(&kept, "kept").unwrap();
    checkout.run(&[
        "resolve-file",
        id,
        kept.to_str().unwrap(),
        "--layer",
        "main",
    ]);
    assert_eq!(fs::read(&path).unwrap(), b"kept");
    checkout.run(&["undo"]);
    let term = side.split_whitespace().nth(1).unwrap();
    checkout.run(&["resolve-term", id, term, "--layer", "main"]);
    assert_eq!(fs::read(&path).unwrap(), b"file");
}

#[test]
fn a_version_of_a_conflict_is_written_byte_for_byte() {
    let checkout = Checkout::new();
    let file = checkout.0.join("file");
    fs::write(&file, b"start\0").unwrap();
    checkout.run(&["init", "versions"]);
    checkout.run(&["layer", "create", "topic"]);
    fs::write(&file, b"main\0\xff\r\n").unwrap();
    checkout.run(&["step"]);
    checkout.run(&["layer", "use", "topic"]);
    fs::remove_file(&file).unwrap();
    checkout.run(&["step"]);
    checkout.run(&["layer", "use", "main"]);
    checkout.conflicted(&["weave", "topic", "--into", "main"]);
    let list = checkout.run(&["weave", "conflicts"]);
    let document = &list["conflicts"][0]["document"];
    let conflict = document["conflictId"].as_str().unwrap();
    let kept = std::env::temp_dir().join(format!("layrs-version-{}", std::process::id()));
    let output = ["--output", kept.to_str().unwrap()];
    for side in document["sides"].as_array().unwrap() {
        let show = [
            "conflict-variant",
            conflict,
            side["termId"].as_str().unwrap(),
        ];
        let show = [&show[..], &["--layer", "main"]].concat();
        let shown = Command::new(env!("CARGO_BIN_EXE_layrs"))
            .current_dir(&checkout.0)
            .args(&show)
            .output()
            .unwrap();
        let shown = String::from_utf8(shown.stdout).unwrap();
        let is_file = side["values"][0]["value"]["kind"] == "file";
        assert_eq!(shown.contains("--output"), is_file, "{shown}");
        outcome(
            &mut layrs(&checkout.0, &[&show[..], &output].concat()),
            is_file,
        );
        assert_eq!(kept.exists(), is_file);
        if is_file {
            assert_eq!(fs::read(&kept).unwrap(), b"main\0\xff\r\n");
            fs::remove_file(&kept).unwrap();
        }
    }
}

#[test]
fn cli_git_cache_resumes_without_source_rejects_wrong_digest_and_exports_only_selected_refs() {
    let mut source = Checkout::new();
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(&source.0)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    };
    git(&["init", "--initial-branch=main"]);
    fs::write(source.0.join("file"), [0, 255, 19]).unwrap();
    git(&["add", "file"]);
    git(&[
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.invalid",
        "commit",
        "-m",
        "cache source",
    ]);
    git(&["branch", "excluded"]);
    let cache = Checkout::new();
    let checkpoint = cache.0.join("scan.cache");
    let descriptor = cache.run(&[
        "git",
        "scan-cache",
        source.0.to_str().unwrap(),
        "--output",
        checkpoint.to_str().unwrap(),
        "--ref",
        "refs/heads/main",
    ]);
    let digest = descriptor["checkpoint"]["digest"].as_str().unwrap();
    assert_eq!(
        descriptor["checkpoint"]["references"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let moved = source.0.with_extension("unavailable");
    assert_eq!(source.0.parent(), Some(std::env::temp_dir().as_path()));
    assert_eq!(moved.parent(), source.0.parent());
    fs::rename(&source.0, &moved).unwrap();
    source.0.0 = moved;
    let checkout = Checkout::new();
    let dry = checkout.run(&[
        "git",
        "import-cache",
        checkpoint.to_str().unwrap(),
        "--digest",
        digest,
        "--dry-run",
    ]);
    assert_eq!(dry["report"]["commits"].as_array().unwrap().len(), 1);
    assert!(!checkout.0.join(".layrs").exists());
    checkout.run(&["init", "Cache import"]);
    let before = checkout.run(&["status"]);
    let refused = Command::new(env!("CARGO_BIN_EXE_layrs"))
        .current_dir(&checkout.0)
        .args([
            "--json",
            "git",
            "import-cache",
            checkpoint.to_str().unwrap(),
            "--digest",
            &format!("sha256:{}", "0".repeat(64)),
        ])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert_eq!(before, checkout.run(&["status"]));
    let imported = checkout.run(&[
        "git",
        "import-cache",
        checkpoint.to_str().unwrap(),
        "--digest",
        digest,
    ]);
    assert_eq!(imported["import"]["alreadyImported"], false);
    let replay = checkout.run(&[
        "git",
        "import-cache",
        checkpoint.to_str().unwrap(),
        "--digest",
        digest,
    ]);
    assert_eq!(replay["import"]["alreadyImported"], true);
    assert_eq!(imported["report"], replay["report"]);
    let destination = cache.0.join("exported.git");
    let exported = checkout.run(&[
        "git",
        "export",
        destination.to_str().unwrap(),
        "--ref",
        "refs/heads/main",
    ]);
    assert_eq!(
        exported["export"]["references"].as_object().unwrap().len(),
        1
    );
    let output = Command::new("git")
        .arg("--git-dir")
        .arg(&destination)
        .args(["show", "refs/heads/main:file"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, [0, 255, 19]);
}

#[test]
fn cli_operation_history_filters_and_cursor_keep_stdout_json() {
    let checkout = Checkout::new();
    checkout.run(&["init", "History"]);
    for n in 0..3 {
        fs::write(checkout.0.join("a"), n.to_string()).unwrap();
        checkout.run(&["step"]);
    }
    let first = checkout.run(&["operation-history", "--search", "capture", "--limit", "1"]);
    assert_eq!(first["operations"].as_array().unwrap().len(), 1);
    let cursor = serde_json::to_string(&first["next"]).unwrap();
    let second = checkout.run(&[
        "operation-history",
        "--search",
        "capture",
        "--limit",
        "10",
        "--cursor",
        &cursor,
    ]);
    assert_eq!(second["anchor"], first["anchor"]);
    assert_eq!(second["operations"].as_array().unwrap().len(), 2);
    let future = checkout.run(&["operation-history", "--since", "9999-01-01T00:00:00Z"]);
    assert!(future["operations"].as_array().unwrap().is_empty());
}

#[test]
fn a_preview_or_a_refused_command_leaves_pending_edits_uncaptured() {
    let checkout = Checkout::new();
    fs::write(checkout.0.join("a"), "base").unwrap();
    checkout.run(&["init", "Preview"]);
    checkout.run(&["marker", "create", "base"]);
    checkout.run(&["layer", "create", "topic"]);
    fs::write(checkout.0.join("a"), "pending edit").unwrap();
    let before = checkout.run(&["status"]);
    let unchanged = || {
        assert_eq!(checkout.run(&["status"]), before);
        assert_eq!(
            fs::read_to_string(checkout.0.join("a")).unwrap(),
            "pending edit"
        );
    };
    let woven = checkout.run(&["weave", "topic", "--into", "main", "--preview"]);
    assert_eq!(woven["merged"], false);
    unchanged();
    let (preview, missing) = ("read-only preview", "missing");
    let unnamed = "No Room or Layer is named other";
    let unknown = "operation:00000000-0000-0000-0000-000000000000";
    for (args, why) in [
        (vec!["replay", "@marker:base", "--preview"], preview),
        (vec!["revert", "@marker:base", "--preview"], preview),
        (vec!["squash", "@marker:base", "--preview"], preview),
        (vec!["layer", "use", "other"], missing),
        (vec!["weave", "other", "--into", "main"], unnamed),
        (vec!["weave", "topic", "--into", "other"], unnamed),
        (vec!["redo", unknown], missing),
        (vec!["restore-view", unknown], missing),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_layrs"))
            .current_dir(&checkout.0)
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains(why));
        unchanged();
    }
}

#[test]
fn cli_weave_conflict_resolution_and_history_keep_both_parents() {
    let checkout = Checkout::new();
    fs::write(checkout.0.join("hello"), b"base\n").unwrap();
    checkout.run(&["init", "Weave"]);
    checkout.run(&["layer", "create", "topic"]);
    fs::write(checkout.0.join("hello"), b"main\n").unwrap();
    checkout.run(&["step"]);
    checkout.run(&["layer", "use", "topic"]);
    fs::write(checkout.0.join("hello"), b"topic\n").unwrap();
    let topic = checkout.run(&["step"])["stepId"]
        .as_str()
        .unwrap()
        .to_owned();
    checkout.run(&["layer", "use", "main"]);
    let preview = checkout.conflicted(&["weave", "topic", "--into", "main", "--preview"]);
    assert_eq!(preview["conflicts"].as_array().unwrap().len(), 1);
    let accepted = checkout.conflicted(&["weave", "topic", "--into", "main"]);
    assert_eq!(accepted["weave"]["materialized"], false);
    assert_eq!(fs::read(checkout.0.join("hello")).unwrap(), b"main\n");
    let conflicts = checkout.run(&["weave", "conflicts"]);
    let conflict = &conflicts["conflicts"][0];
    let term = conflict["document"]["sides"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["provenance"]["stepId"] == topic)
        .unwrap()["termId"]
        .as_str()
        .unwrap();
    let other = conflict["document"]["sides"]
        .as_array()
        .unwrap()
        .iter()
        .find(|side| side["termId"] != term)
        .unwrap()["termId"]
        .as_str()
        .unwrap();
    let variant = checkout.run(&[
        "conflict-variant",
        conflict["conflictId"].as_str().unwrap(),
        term,
        "--layer",
        "main",
    ]);
    assert_eq!(variant["termId"], term);
    assert_eq!(variant["text"], "topic\n");
    let comparison = checkout.run(&[
        "conflict-variant",
        conflict["conflictId"].as_str().unwrap(),
        term,
        "--layer",
        "main",
        "--against",
        other,
    ]);
    assert_eq!(comparison["available"], true);
    assert_eq!(comparison["changes"][0]["path"], "hello");
    let lines = comparison["changes"][0]["textDiff"].as_array().unwrap();
    assert!(
        lines
            .iter()
            .any(|line| line["op"] == "delete" && line["text"] == "main\n")
    );
    assert!(
        lines
            .iter()
            .any(|line| line["op"] == "insert" && line["text"] == "topic\n")
    );
    let previous = checkout.run(&["timeline"]);
    for command in [
        ["weave", "continue"],
        ["weave", "abort"],
        ["conflict", "continue"],
        ["conflict", "abort"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_layrs"))
            .current_dir(&checkout.0)
            .args(command)
            .output()
            .unwrap();
        assert!(!output.status.success());
        let message = String::from_utf8_lossy(&output.stderr);
        assert!(message.contains("resolve-term"), "{message}");
    }
    assert_eq!(checkout.run(&["timeline"]), previous);
    assert_eq!(fs::read(checkout.0.join("hello")).unwrap(), b"main\n");
    let resolved = checkout.run(&[
        "resolve-term",
        conflict["conflictId"].as_str().unwrap(),
        term,
        "--layer",
        "main",
    ]);
    assert_eq!(resolved["resolution"]["materialized"], true);
    assert_eq!(fs::read(checkout.0.join("hello")).unwrap(), b"topic\n");
    assert!(
        checkout.run(&["weave", "conflicts"])["conflicts"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let history = checkout.run(&["history", "main", "--limit", "2"]);
    assert_eq!(history["steps"].as_array().unwrap().len(), 2);
    assert!(history["next"].is_object());
    checkout.run(&["undo"]);
    let replacement = Checkout::new();
    let file = replacement.0.join("resolved.bin");
    fs::write(&file, [0, 255, 10, 13]).unwrap();
    let preview = checkout.run(&[
        "resolve-file",
        conflict["conflictId"].as_str().unwrap(),
        file.to_str().unwrap(),
        "--layer",
        "main",
        "--preview",
    ]);
    assert!(preview["conflicts"].as_array().unwrap().is_empty());
    assert_eq!(fs::read(checkout.0.join("hello")).unwrap(), b"main\n");
    checkout.run(&[
        "resolve-file",
        conflict["conflictId"].as_str().unwrap(),
        file.to_str().unwrap(),
        "--layer",
        "main",
    ]);
    assert_eq!(
        fs::read(checkout.0.join("hello")).unwrap(),
        [0, 255, 10, 13]
    );
}

/// The folder is read in blocks, never whole files in memory.
#[test]
fn conflicts_are_recorded_and_resolved_beside_a_file_larger_than_64_mib() {
    let checkout = Checkout::new();
    let hello = checkout.0.join("hello");
    let large = checkout.0.join("large.bin");
    let length = 64 * 1024 * 1024 + 1;
    fs::File::create(&large).unwrap().set_len(length).unwrap();
    fs::write(&hello, b"base\n").unwrap();
    checkout.run(&["init", "Large"]);
    checkout.run(&["layer", "create", "topic"]);
    fs::write(&hello, b"main\n").unwrap();
    let main = checkout.run(&["step"])["stepId"].clone();
    checkout.run(&["layer", "use", "topic"]);
    fs::write(&hello, b"topic\n").unwrap();
    let topic = checkout.run(&["step"])["stepId"].clone();
    checkout.run(&["layer", "use", "main"]);
    checkout.conflicted(&["weave", "topic", "--into", "main"]);

    let conflicts = checkout.run(&["weave", "conflicts"]);
    let conflict = &conflicts["conflicts"][0];
    let side = conflict["document"]["sides"]
        .as_array()
        .unwrap()
        .iter()
        .find(|side| side["provenance"]["stepId"] == topic)
        .unwrap();
    checkout.run(&[
        "resolve-term",
        conflict["conflictId"].as_str().unwrap(),
        side["termId"].as_str().unwrap(),
        "--layer",
        "main",
    ]);
    assert_eq!(fs::read(&hello).unwrap(), b"topic\n");

    // "main" is no longer there to be taken back: this rewrite conflicts.
    let main = main.as_str().unwrap();
    let preview = checkout.conflicted(&["revert", main, "--preview"]);
    assert_eq!(preview["preview"]["conflictCount"], 1);
    checkout.conflicted(&["revert", main]);
    let conflicts = checkout.run(&["weave", "conflicts"]);
    assert_eq!(conflicts["conflicts"].as_array().unwrap().len(), 1);
    assert_eq!(fs::read(&hello).unwrap(), b"topic\n");
    assert_eq!(fs::metadata(&large).unwrap().len(), length);
}

#[test]
fn a_command_that_conflicts_says_so_and_where_to_see_it() {
    let checkout = Checkout::new();
    let file = checkout.0.join("list.txt");
    let lines = |second: &str| {
        let mut lines: Vec<_> = (0..600).map(|line| format!("line {line}")).collect();
        lines[1] = second.into();
        lines.join("\n")
    };
    let exits = |status: i32, args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_layrs"));
        let output = command.current_dir(&checkout.0).args(args).output();
        let output = output.unwrap();
        assert_eq!(output.status.code(), Some(status), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let said = |args: &[&str]| exits(0, args);
    fs::write(&file, lines("base")).unwrap();
    checkout.run(&["init", "Large"]);
    fs::write(&file, lines("first")).unwrap();
    let first = checkout.run(&["step"])["stepId"].clone();
    fs::write(&file, lines("second")).unwrap();
    checkout.run(&["step"]);
    assert_eq!(said(&["weave", "conflicts"]).trim(), "None.");

    let reverted = exits(3, &["revert", first.as_str().unwrap()]);
    assert!(reverted.starts_with("1 conflict(s) in Step "), "{reverted}");
    assert_eq!(fs::read_to_string(&file).unwrap(), lines("second"));
    let listed = said(&["weave", "conflicts"]);
    let conflicts = checkout.run(&["weave", "conflicts"]);
    let conflict = &conflicts["conflicts"][0];
    assert!(listed.starts_with("list.txt  "), "{listed}");
    assert!(listed.contains(conflict["conflictId"].as_str().unwrap()));
    for side in conflict["document"]["sides"].as_array().unwrap() {
        assert!(listed.contains(side["termId"].as_str().unwrap()));
    }
    assert!(said(&["status"]).contains("Unresolved conflict"));
    assert_eq!(checkout.run(&["status"])["conflicted"], true);
    checkout.run(&["undo"]);
    assert!(said(&["status"]).contains("Working tree clean"));

    // The Layer that the conflict lands on need not be the active one.
    // A shell runs nothing of its name when the command is copied.
    for (name, edit) in [("my side", "third"), ("my `side`", "fourth")] {
        let created = checkout.run(&["layer", "create", name]);
        fs::write(&file, lines(edit)).unwrap();
        checkout.run(&["step"]);
        checkout.run(&["layer", "use", name]);
        fs::write(&file, lines("other")).unwrap();
        checkout.run(&["step"]);
        checkout.run(&["layer", "use", "main"]);
        let woven = exits(3, &["weave", "main", "--into", name]);
        let label = match name {
            "my side" => "\"my side\"",
            _ => created["layer"]["layerId"].as_str().unwrap(),
        };
        let see = format!("`layrs weave conflicts --layer {label}`");
        assert!(woven.contains(&see), "{woven}");
        assert_eq!(said(&["weave", "conflicts"]).trim(), "None.");
        let listed = said(&["weave", "conflicts", "--layer", name]);
        assert!(listed.starts_with("list.txt  "), "{listed}");
    }

    // An undo takes away the edits alone, and they come back as it says.
    let before = fs::read_to_string(&file).unwrap();
    fs::write(&file, "edited").unwrap();
    let undone = said(&["undo"]);
    assert!(undone.contains("`layrs redo` brings them back"), "{undone}");
    assert_eq!(fs::read_to_string(&file).unwrap(), before);
    checkout.run(&["redo"]);
    assert_eq!(fs::read_to_string(&file).unwrap(), "edited");
    // Those the redo shows again were not taken away.
    checkout.run(&["undo"]);
    fs::write(&file, "edited").unwrap();
    let redone = said(&["redo"]);
    assert!(!redone.contains("brings them back"), "{redone}");
    assert_eq!(fs::read_to_string(&file).unwrap(), "edited");
}

#[test]
fn cli_initializes_captures_switches_restores_and_reopens_native_history() {
    let checkout = Checkout::new();
    fs::write(checkout.0.join("hello"), b"first").unwrap();
    checkout.run(&["init", "Small team"]);
    assert!(checkout.0.join(".layrs/FORMAT").exists());
    assert_eq!(checkout.run(&["status"])["dirty"], false);
    let marker = checkout.run(&["marker", "create", "baseline"]);
    checkout.run(&["layer", "create", "draft"]);
    checkout.run(&["layer", "use", "draft"]);
    fs::write(checkout.0.join("hello"), [0, 255, 42]).unwrap();
    assert_eq!(checkout.run(&["step"])["status"], "captured");
    checkout.run(&["layer", "use", "main"]);
    assert_eq!(fs::read(checkout.0.join("hello")).unwrap(), b"first");
    checkout.run(&["layer", "use", "draft"]);
    assert_eq!(fs::read(checkout.0.join("hello")).unwrap(), [0, 255, 42]);
    checkout.run(&[
        "restore",
        marker["marker"]["targetStepId"].as_str().unwrap(),
        "--path",
        "hello",
    ]);
    assert_eq!(fs::read(checkout.0.join("hello")).unwrap(), b"first");
    checkout.run(&["undo"]);
    assert_eq!(fs::read(checkout.0.join("hello")).unwrap(), [0, 255, 42]);
    checkout.run(&["redo"]);
    assert_eq!(fs::read(checkout.0.join("hello")).unwrap(), b"first");
    checkout.run(&["release", "create", "1.0.0"]);
    assert_eq!(
        checkout.run(&["releases"])["releases"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(
        checkout.run(&["timeline"])["operations"]
            .as_array()
            .unwrap()
            .len()
            >= 10
    );
    assert_eq!(checkout.run(&["recover"])["recovered"], 0);
}

#[test]
fn cli_runs_from_a_file_of_the_project() {
    let checkout = Checkout::new();
    fs::write(checkout.0.join("notes"), b"notes").unwrap();
    checkout.run(&["init", "Notes"]);
    let from = |path: &str, args: &[&str], success| {
        let path = checkout.0.join(path);
        let args = [&["--space", path.to_str().unwrap()], args].concat();
        outcome(&mut layrs(&checkout.0, &args), success)
    };
    for args in [&["status"][..], &["room", "list"], &["worktree", "list"]] {
        assert_eq!(from("notes", args, true), checkout.run(args));
    }
    let nobody = ["weave", "nobody"];
    assert_eq!(
        from("notes", &nobody, false),
        outcome(&mut layrs(&checkout.0, &nobody), false)
    );
    from("notes/below", &["status"], false);
    #[cfg(unix)]
    for path in ["notes/", "notes/.", "notes/../notes"] {
        from(path, &["status"], false);
    }
}

#[test]
fn cli_replay_revert_squash_and_named_selection_preserve_points() {
    let checkout = Checkout::new();
    fs::write(checkout.0.join("a"), b"zero\n").unwrap();
    checkout.run(&["init", "Rewrite"]);
    checkout.run(&["layer", "create", "alternate"]);
    fs::write(checkout.0.join("a"), b"one\n").unwrap();
    let first = checkout.run(&["step"])["stepId"]
        .as_str()
        .unwrap()
        .to_owned();
    checkout.run(&["marker", "create", "one"]);
    fs::write(checkout.0.join("b"), b"independent").unwrap();
    checkout.run(&["step"]);
    let preview = checkout.run(&["revert", "@marker:one", "--preview"]);
    assert_eq!(preview["preview"]["conflictCount"], 0);
    assert_eq!(fs::read(checkout.0.join("a")).unwrap(), b"one\n");
    checkout.run(&["revert", "@marker:one"]);
    assert_eq!(fs::read(checkout.0.join("a")).unwrap(), b"zero\n");
    assert_eq!(fs::read(checkout.0.join("b")).unwrap(), b"independent");
    checkout.run(&["undo"]);
    checkout.run(&["squash", &first, "--preview"]);
    checkout.run(&["squash", &first]);
    assert_eq!(
        checkout.run(&["markers"])["markers"][0]["targetStepId"],
        first
    );
    checkout.run(&["layer", "use", "alternate"]);
    checkout.run(&["replay", "@marker:one", "--preview"]);
    checkout.run(&["replay", "@marker:one"]);
    assert_eq!(fs::read(checkout.0.join("a")).unwrap(), b"one\n");
    assert!(!checkout.0.join("b").exists());
    let restore = ["restore", "@layer:main", "--path", "b"];
    assert!(checkout.run(&restore)["capturedStepId"].is_null());
    assert_eq!(fs::read(checkout.0.join("b")).unwrap(), b"independent");
    fs::write(checkout.0.join("b"), b"edited").unwrap();
    assert!(checkout.run(&restore)["capturedStepId"].is_string());
}

#[test]
fn cli_git_import_and_export_use_real_repositories() {
    let source = Checkout::new();
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(&source.0)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    };
    git(&["init", "--initial-branch=main"]);
    fs::write(source.0.join("raw"), [0, 255, 42]).unwrap();
    git(&["add", "raw"]);
    git(&[
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.invalid",
        "commit",
        "-m",
        "source",
    ]);
    let checkout = Checkout::new();
    git(&["branch", "excluded"]);
    let all = checkout.run(&["git", "import", source.0.to_str().unwrap(), "--dry-run"]);
    assert_eq!(all["report"]["references"].as_array().unwrap().len(), 2);
    let selected = checkout.run(&[
        "git",
        "import",
        source.0.to_str().unwrap(),
        "--dry-run",
        "--ref",
        "refs/heads/main",
    ]);
    assert_eq!(
        selected["report"]["references"].as_array().unwrap().len(),
        1
    );
    assert!(
        !checkout.0.join(".layrs").exists(),
        "dry run must not initialize a checkout"
    );
    checkout.run(&["init", "Imported"]);
    checkout.run(&[
        "git",
        "import",
        source.0.to_str().unwrap(),
        "--ref=refs/heads/main",
    ]);
    let destination = checkout.0.join(".layrs/test-export.git");
    checkout.run(&["git", "export", destination.to_str().unwrap()]);
    let output = Command::new("git")
        .arg("--git-dir")
        .arg(destination)
        .args(["fsck", "--strict"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn cli_remote_refuses_insecure_origin_before_reading_credentials() {
    let checkout = Checkout::new();
    let output = Command::new(env!("CARGO_BIN_EXE_layrs"))
        .current_dir(&checkout.0)
        .args([
            "--json",
            "remote",
            "whoami",
            "--endpoint",
            "http://example.invalid",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["ok"], false);
    assert!(String::from_utf8_lossy(&output.stdout).contains("HTTPS"));
}

#[test]
fn restore_preview_refuses_changed_work_and_marker_visibility_preserves_it() {
    let checkout = Checkout::new();
    fs::write(checkout.0.join("file.txt"), b"original").unwrap();
    checkout.run(&["init", "Restore guards"]);
    let marker = checkout.run(&["marker", "create", "baseline"])["marker"].clone();
    let id = marker["markerId"].as_str().unwrap();
    let step = marker["targetStepId"].as_str().unwrap();
    checkout.run(&["marker", "hide", id]);
    fs::write(checkout.0.join("file.txt"), b"uncommitted").unwrap();
    let shown = checkout.run(&["marker", "show", id]);
    assert_eq!(shown["marker"], marker);
    assert_eq!(
        fs::read(checkout.0.join("file.txt")).unwrap(),
        b"uncommitted"
    );
    assert_eq!(checkout.run(&["status"])["dirty"], true);
    let before = checkout.run(&["timeline"]);
    let preview = checkout.run(&["restore", step, "--path", "file.txt", "--preview"]);
    let human = Command::new(env!("CARGO_BIN_EXE_layrs"))
        .current_dir(&checkout.0)
        .args(["restore", step, "--path", "file.txt", "--preview"])
        .output()
        .unwrap();
    assert!(human.status.success());
    let text = String::from_utf8(human.stdout).unwrap();
    assert!(text.contains("Read-only restore preview") && text.contains("--expected"));
    assert!(text.contains("-uncommitted") && text.contains("+original"));
    let first_operation = before["operations"].as_array().unwrap().last().unwrap()["operationId"]
        .as_str()
        .unwrap();
    let view = checkout.run(&["restore-view", first_operation, "--preview"]);
    assert_eq!(view["preview"]["operationId"], first_operation);
    assert_eq!(view["preview"]["layerHeads"].as_array().unwrap().len(), 1);
    assert_eq!(
        before,
        checkout.run(&["timeline"]),
        "preview must not capture pending work"
    );
    assert!(
        preview["preview"]["collisions"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let guard = serde_json::to_string(&preview["preview"]["expected"]).unwrap();
    fs::write(checkout.0.join("file.txt"), b"changed after preview").unwrap();
    let refused = Command::new(env!("CARGO_BIN_EXE_layrs"))
        .current_dir(&checkout.0)
        .args([
            "--json",
            "restore",
            step,
            "--path",
            "file.txt",
            "--expected",
            &guard,
        ])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert_eq!(before, checkout.run(&["timeline"]));
    assert_eq!(
        fs::read(checkout.0.join("file.txt")).unwrap(),
        b"changed after preview"
    );
    let fresh = checkout.run(&["restore", step, "--path", "file.txt", "--preview"]);
    let guard = serde_json::to_string(&fresh["preview"]["expected"]).unwrap();
    let guarded = ["restore", step, "--path", "file.txt", "--expected", &guard];
    let restored = checkout.run(&guarded);
    assert_eq!(fs::read(checkout.0.join("file.txt")).unwrap(), b"original");
    assert!(restored["capturedStepId"].is_string(), "{restored}");
    assert_eq!(checkout.run(&["markers"])["markers"][0], marker);
    checkout.run(&["undo"]);
    assert_eq!(
        fs::read(checkout.0.join("file.txt")).unwrap(),
        b"changed after preview"
    );

    // A guarded View names the Step that took the edits, as an undo does.
    fs::write(checkout.0.join("file.txt"), b"edited").unwrap();
    let view = checkout.run(&["restore-view", first_operation, "--preview"]);
    let guard = serde_json::to_string(&view["preview"]["expected"]).unwrap();
    let shown = checkout.run(&["restore-view", first_operation, "--expected", &guard]);
    assert!(shown["capturedStepId"].is_string(), "{shown}");
}

#[test]
fn doctor_reports_corruption_without_repairing_or_requiring_normal_open() {
    let checkout = Checkout::new();
    // Incompressible and over the inline limit (256 KiB): every format keeps
    // the initial content in a file to damage, not in SQLite.
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    let payload: Vec<u8> = (0..300 * 1024)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect();
    fs::write(checkout.0.join("payload"), &payload).unwrap();
    checkout.run(&["init", "Diagnosis"]);
    let healthy = checkout.run(&["doctor"]);
    assert_eq!(healthy["clean"], true);
    assert_eq!(healthy["complete"], true);
    assert!(healthy["checkedObjects"].as_u64().unwrap() > 0);
    let mut pending = vec![checkout.0.join(".layrs/objects")];
    let object = loop {
        let directory = pending.pop().expect("initialized CAS contains objects");
        let mut found = None;
        for entry in fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                pending.push(entry.path());
            } else if entry.file_type().unwrap().is_file() {
                found = Some(entry.path());
                break;
            }
        }
        if let Some(path) = found {
            break path;
        }
    };
    fs::write(&object, b"intentional corruption").unwrap();
    let format = fs::read(checkout.0.join(".layrs/FORMAT")).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_layrs"))
        .current_dir(&checkout.0)
        .args(["--json", "doctor"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["ok"], true);
    assert_eq!(report["data"]["clean"], false);
    assert!(!report["data"]["findings"].as_array().unwrap().is_empty());
    assert_eq!(fs::read(&object).unwrap(), b"intentional corruption");
    assert_eq!(fs::read(checkout.0.join("payload")).unwrap(), payload);
    assert_eq!(fs::read(checkout.0.join(".layrs/FORMAT")).unwrap(), format);
}

#[test]
fn local_identity_attributes_new_captures_and_both_history_filters() {
    let checkout = Checkout::new();
    checkout.run(&["init", "Attribution"]);
    assert!(checkout.run(&["identity"])["identity"].is_null());
    checkout.run(&[
        "identity",
        "--actor",
        "actor:local-alice",
        "--device",
        "device:laptop",
        "--name",
        "Alice",
    ]);
    fs::write(checkout.0.join("file"), b"attributed\n").unwrap();
    checkout.run(&["step"]);
    let identity = checkout.run(&["identity"]);
    assert_eq!(identity["identity"]["actorId"], "actor:local-alice");
    let operations = checkout.run(&["operation-history", "--actor", "actor:local-alice"]);
    assert_eq!(operations["operations"].as_array().unwrap().len(), 1);
    let history = checkout.run(&[
        "history",
        "@layer:main",
        "--actor",
        "actor:local-alice",
        "--since",
        "2020-01-01T00:00:00Z",
    ]);
    assert_eq!(history["steps"].as_array().unwrap().len(), 1);
    assert!(
        checkout.run(&["history", "@layer:main", "--actor", "actor:nobody"])["steps"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(checkout.run(&["doctor"])["clean"], true);
}
