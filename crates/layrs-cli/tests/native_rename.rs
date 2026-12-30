mod command;

use command::*;
use serde_json::Value;
use std::{fs, process::Command};

struct Checkout(TempDir);
impl Checkout {
    fn new() -> Self {
        Self(TempDir::best_effort("cli-rename"))
    }
    fn command(&self, args: &[&str]) -> Command {
        let mut command = layrs(&self.0, args);
        command
            .env_remove("LAYRS_LENS_WORKER")
            .env_remove("LAYRS_LENS_WORKER_SHA256");
        command
    }
    fn run(&self, args: &[&str]) -> Value {
        outcome(&mut self.command(args), true)
    }
}

#[test]
fn cli_rename_refuses_single_file_reads_and_resolves_all_coupled_paths() {
    let checkout = Checkout::new();
    fs::write(checkout.0.join("old"), b"same").unwrap();
    checkout.run(&["init", "Rename"]);
    checkout.run(&["layer", "create", "topic"]);
    checkout.run(&["layer", "use", "topic"]);
    fs::rename(checkout.0.join("old"), checkout.0.join("new")).unwrap();
    let source = checkout.run(&["step"])["stepId"]
        .as_str()
        .unwrap()
        .to_owned();
    checkout.run(&["layer", "use", "main"]);
    fs::write(checkout.0.join("old"), b"changed").unwrap();
    checkout.run(&["step"]);
    assert_eq!(
        conflicted(&mut checkout.command(&["weave", "topic", "--into", "main"]))["weave"]["materialized"],
        false
    );
    let conflicts = checkout.run(&["weave", "conflicts"]);
    assert_eq!(conflicts["conflicts"].as_array().unwrap().len(), 1);
    let conflict = &conflicts["conflicts"][0];
    let id = conflict["conflictId"].as_str().unwrap();
    assert_eq!(conflict["document"]["kind"], "rename");
    assert_eq!(
        conflict["document"]["placements"].as_array().unwrap().len(),
        2
    );
    let term = conflict["document"]["sides"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["provenance"]["stepId"] == source)
        .unwrap()["termId"]
        .as_str()
        .unwrap();
    let replacement = Checkout::new();
    let edited = replacement.0.join("edited");
    fs::write(&edited, b"manual").unwrap();
    let before = checkout.run(&["timeline"]);
    for args in [
        vec!["conflict-variant", id, term, "--layer", "main"],
        vec![
            "conflict-variant",
            id,
            term,
            "--against",
            term,
            "--layer",
            "main",
        ],
        vec![
            "resolve-file",
            id,
            edited.to_str().unwrap(),
            "--layer",
            "main",
        ],
    ] {
        assert!(!checkout.command(&args).output().unwrap().status.success());
    }
    assert_eq!(checkout.run(&["timeline"]), before);
    assert_eq!(fs::read(checkout.0.join("old")).unwrap(), b"changed");
    assert!(!checkout.0.join("new").exists());
    let preview = checkout.run(&["resolve-term", id, term, "--layer", "main", "--preview"]);
    assert!(preview["conflicts"].as_array().unwrap().is_empty());
    assert_eq!(checkout.run(&["timeline"]), before);
    let resolved = checkout.run(&["resolve-term", id, term, "--layer", "main"]);
    assert_eq!(resolved["resolution"]["materialized"], true);
    assert!(!checkout.0.join("old").exists());
    assert_eq!(fs::read(checkout.0.join("new")).unwrap(), b"same");
    checkout.run(&["undo"]);
    assert_eq!(
        checkout.run(&["weave", "conflicts"])["conflicts"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(fs::read(checkout.0.join("old")).unwrap(), b"changed");
    assert!(!checkout.0.join("new").exists());
}
