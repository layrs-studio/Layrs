//! Texts merged by lines, without a Lens: the server takes the merges, over any
//! number of bases, and the resolution of a single block.
use crate::endpoint::applied;
use layrs_client_core::native_scm::{NativeRemote, NativeWorkspace};
use layrs_core::scm::{ConflictId, LayerId, ObjectId, StepId};
use layrs_sync::v3::LayerMutationMode;
use layrs_weave::graph_merge::ConflictBlockResolution;
use serde_json::Value;
use std::{collections::BTreeMap, fs, path::Path};

const LINES: usize = 100_000;

fn text(changes: &[(usize, &str)]) -> String {
    let changes = BTreeMap::from_iter(changes.iter().copied());
    let line = |n| format!("{} {n}\r\n", changes.get(&n).unwrap_or(&"a line"));
    (0..LINES).map(line).collect()
}

fn on_layer(workspace: &NativeWorkspace, name: &str) -> (LayerId, StepId) {
    let state = workspace.state().unwrap();
    let layer = state.layers.iter().find(|layer| layer.name() == name);
    let layer = layer.unwrap().id().clone();
    let heads = state.view.layer_heads().iter();
    let mut heads = heads.filter(|heads| heads.layer_id() == &layer);
    let head = heads.next().unwrap().step_ids()[0].clone();
    (layer, head)
}

pub fn run(remote: &NativeRemote, root: &Path) {
    let [author, reader] = ["texts-author", "texts-reader"].map(|name| root.join(name));
    fs::create_dir(&author).unwrap();
    fs::create_dir(&reader).unwrap();
    fs::write(author.join("long"), text(&[])).unwrap();
    let a = NativeWorkspace::initialize(&author, "Texts").unwrap();
    a.create_layer("topic").unwrap();
    let edit = |layer: &str, changes: &[(usize, &str)], added: Option<&str>| {
        a.switch_layer(layer).unwrap();
        fs::write(author.join("long"), text(changes)).unwrap();
        if let Some(added) = added {
            fs::write(author.join("added"), added).unwrap();
        }
        a.capture().unwrap();
        on_layer(&a, layer).1
    };
    let merge = |source: StepId, target: &str| {
        a.switch_layer(target).unwrap();
        let layer = on_layer(&a, target).0;
        let preview =
            a.preview_structural_merge(&[source], &layer, Default::default(), Default::default());
        let preview = preview.unwrap();
        (a.accept_merge(&preview).unwrap(), preview)
    };
    // Each side takes the first Step of the other: two bases for the next merge.
    let (first, second, last) = ((0, "first"), (LINES - 2, "second"), (LINES - 1, "last"));
    let main = edit("main", &[first], None);
    let topic = edit("topic", &[last], None);
    assert!(merge(topic, "main").0.materialized);
    edit("topic", &[second, last], None);
    assert!(merge(main, "topic").0.materialized);
    let both = fs::read_to_string(author.join("long")).unwrap();
    assert!(both == text(&[first, second, last]));
    let provision = remote.provision(&a, "texts", "texts", None).unwrap();
    applied(remote.publish(&a, LayerMutationMode::Advance));

    edit(
        "main",
        &[first, last, (50, "main"), (90, "main")],
        Some("main\r\n"),
    );
    let changes = [first, second, last, (50, "topic")];
    let topic = edit("topic", &changes, Some("topic\r\n"));
    let (merged, preview) = merge(topic, "main");
    assert_eq!(preview.plan().merge_bases().len(), 2);
    assert_eq!(merged.conflict_ids.len(), 2);
    applied(remote.publish(&a, LayerMutationMode::Advance));

    let space = &provision.space_id;
    let b = remote.clone_into(&reader, space, "Reader").unwrap();
    let main = on_layer(&b, "main").0;
    let conflicts = b.layer_conflicts(&main).unwrap();
    assert_eq!(conflicts, a.layer_conflicts(&main).unwrap());
    // One at a time, each published before the next.
    for (index, conflict) in conflicts.iter().enumerate() {
        let document = &conflict["document"];
        assert_eq!(document["lensPin"], Value::Null);
        assert_eq!(document["blocks"].as_array().unwrap().len(), 1);
        let block = &document["blocks"][0];
        assert_eq!(block["baseValues"], serde_json::json!([]));
        let sides = block["sideValues"].as_array().unwrap();
        let id = |value: &Value| ObjectId::parse(value.as_str().unwrap()).unwrap();
        let answer = ConflictBlockResolution::Manual {
            bytes: format!("answer {index}\r\n").into_bytes(),
            source_term_ids: sides.iter().map(|side| id(&side["termId"])).collect(),
        };
        let conflict = ConflictId::parse(document["conflictId"].as_str().unwrap()).unwrap();
        let choices = BTreeMap::from([(id(&block["blockId"]), answer)]);
        let choices = BTreeMap::from([(conflict, choices)]);
        let preview = b.preview_conflict_blocks(&main, &choices, Default::default());
        b.accept_conflict_resolution(&preview.unwrap()).unwrap();
        applied(remote.publish(&b, LayerMutationMode::Advance));
    }
    assert!(remote.receive(&a).unwrap().materialized);
    let expected = text(&[first, (90, "main"), second, last]);
    let expected = expected.replacen("a line 50\r\n", "answer 1\r\n", 1);
    for folder in [&author, &reader] {
        assert_eq!(fs::read(folder.join("added")).unwrap(), b"answer 0\r\n");
        assert!(fs::read_to_string(folder.join("long")).unwrap() == expected);
    }
}
