//! The digest of a status answer: "unchanged" is returned exactly when the
//! whole answer is the one its caller already holds.
use layrs_client_core::native_scm::{execute_workspace, NativeWorkspace};
use layrs_store_local::scm_v1::materialize::{MaterializationFaults, MaterializationPoint};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

mod temp_dir;
use temp_dir::TempDir;

fn act(root: &Path, request: Value) -> Value {
    execute_workspace(root, serde_json::from_value(request).unwrap()).unwrap()
}

fn status(root: &Path) -> Value {
    act(root, json!({"action":"status"}))
}

fn known(root: &Path, digest: &str) -> Value {
    act(root, json!({"action":"status","known":digest}))
}

/// The digest of the current answer, which must otherwise be a plain status.
fn digest(root: &Path, held: &str) -> String {
    let mut answer = known(root, held);
    let digest = answer.as_object_mut().unwrap().remove("digest").unwrap();
    assert_eq!(answer, status(root));
    digest.as_str().unwrap().to_owned()
}

struct Interrupt;
impl MaterializationFaults for Interrupt {
    fn check(&self, point: MaterializationPoint) -> std::io::Result<()> {
        match point {
            MaterializationPoint::BeforeMetadata => Err(std::io::Error::other("interrupted")),
            _ => Ok(()),
        }
    }
}

#[test]
fn a_status_is_unchanged_only_when_its_whole_answer_is() {
    let root = TempDir::new("status-digest");
    fs::write(root.join("a.txt"), "one\ntwo\n").unwrap();
    let workspace = NativeWorkspace::initialize(&*root, "Status digest").unwrap();
    let initial = workspace.state().unwrap().view.layer_heads()[0].step_ids()[0].clone();
    assert!(status(&root).get("digest").is_none());

    let large = vec![b'x'; 9 * 1024 * 1024];
    type Step<'a> = (&'a str, Box<dyn Fn() + 'a>);
    let write = |path: &'static str, text: &'static [u8]| {
        let file = root.join(path);
        Box::new(move || fs::write(&file, text).unwrap())
    };
    let run = |request: Value| {
        let root = &root;
        Box::new(move || drop(act(root, request.clone())))
    };
    let mut steps: Vec<Step> = vec![
        ("clean", Box::new(|| ())),
        ("edited", write("a.txt", b"one\n2wo\n")),
        ("same length", write("a.txt", b"one\n3wo\n")),
        ("added", write("b.txt", b"b\n")),
        ("binary", write("b.txt", b"\0\n")),
        ("captured", run(json!({"action":"capture"}))),
        (
            "marker",
            run(json!({"action":"createMarker","name":"m","notes":""})),
        ),
        (
            "deleted",
            Box::new(|| fs::remove_file(root.join("b.txt")).unwrap()),
        ),
    ];
    #[cfg(unix)]
    steps.push((
        "executable",
        Box::new(|| {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(root.join("a.txt"), fs::Permissions::from_mode(0o755)).unwrap()
        }),
    ));
    // Past the size that includes the text of every change.
    steps.push((
        "large",
        Box::new(|| fs::write(root.join("c.bin"), &large).unwrap()),
    ));

    let mut seen: Vec<String> = Vec::new();
    for (step, change) in &steps {
        change();
        let held = seen.last().cloned().unwrap_or_default();
        let next = digest(&root, &held);
        assert!(!seen.contains(&next), "{step}");
        assert_eq!(
            known(&root, &next),
            json!({"unchanged":true,"digest":next}),
            "{step}"
        );
        // Neither an older digest nor an unknown one is confirmed.
        for other in seen.iter().map(String::as_str).chain(["", "?"]) {
            assert_eq!(digest(&root, other), next, "{step}");
        }
        seen.push(next);
    }

    let held = seen.last().unwrap();
    // A folder that cannot be compared is an error, never "unchanged".
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        let unnamed = root.join(std::ffi::OsStr::from_bytes(b"\xff"));
        fs::write(&unnamed, "").unwrap();
        let request = json!({"action":"status","known":held});
        assert!(execute_workspace(&*root, serde_json::from_value(request).unwrap()).is_err());
        fs::remove_file(unnamed).unwrap();
        assert_eq!(&digest(&root, ""), held);
    }

    // A pending repair is another answer.
    act(&root, json!({"action":"capture"}));
    let captured = digest(&root, held);
    assert!(workspace
        .restore_step_with_faults(&initial, None, &Interrupt)
        .is_err());
    assert_eq!(status(&root)["needsRepair"], true);
    assert_ne!(digest(&root, &captured), captured);
}

#[test]
fn a_digest_belongs_to_one_worktree() {
    let area = TempDir::new("status-digest-worktrees");
    let root = area.directory("primary");
    fs::write(root.join("a.txt"), "one\n").unwrap();
    let workspace = NativeWorkspace::initialize(&root, "Two folders").unwrap();
    let state = workspace.state().unwrap();
    let head = &state.view.layer_heads()[0];
    let other = area.directory("other");
    workspace
        .create_worktree(&other, head.layer_id(), &head.step_ids()[0])
        .unwrap();
    let (here, there) = (digest(&root, ""), digest(&other, ""));
    assert_ne!(here, there);
    assert_eq!(digest(&other, &here), there);
    assert_eq!(digest(&root, &there), here);
}
