//! An `init` that cannot write its first Step, as on a full disk.
#![cfg(unix)]
mod command;

use command::*;
use std::{fs, process::Command};

#[test]
fn a_failed_init_keeps_its_marker_and_is_run_again() {
    let root = TempDir::best_effort("failed-init");
    // Its first pack is larger than any file this `init` may write.
    let mut seed = 1_u64;
    let noise = std::iter::repeat_with(|| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        (seed >> 56) as u8
    });
    fs::write(root.join("large"), noise.take(4 << 20).collect::<Vec<_>>()).unwrap();
    let limited = "trap '' XFSZ; ulimit -f 4096; exec \"$0\" --json init Large";
    let mut failing = Command::new("sh");
    failing
        .current_dir(&*root)
        .args(["-c", limited, env!("CARGO_BIN_EXE_layrs")]);
    let refusal = outcome(&mut failing, false).to_string();
    assert!(refusal.contains("run `layrs init` again"), "{refusal}");
    let store = root.join(".layrs");
    let left: Vec<_> = fs::read_dir(&store)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(left.contains(&"FORMAT".into()), "{left:?}");
    assert!(!left.contains(&"objects".into()), "{left:?}");

    run(&root, &["init", "Large"], true);
    assert_eq!(run(&root, &["doctor"], true)["clean"], true);
}
