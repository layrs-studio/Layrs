//! Merges of whole histories, those of sides that took the same work apart and
//! so have several merge bases. Each must give what `git` gives on the same one.
use super::*;

/// The content of a file that is one line, and of one in Conflict.
type Files = BTreeMap<String, String>;
const CONFLICT: &str = "in conflict";

#[derive(Default)]
struct History(MergeObjects);

impl History {
    fn step(&mut self, files: &Files, parents: &[&StepId]) -> StepId {
        let files = files.iter();
        let files = files.map(|(path, text)| (path.clone(), text.clone().into_bytes()));
        let mut parents: Vec<_> = parents.iter().map(|id| (*id).clone()).collect();
        parents.sort();
        lazy::snapshot(&mut self.0, &files.collect(), &parents)
    }

    fn start(&mut self, files: &[(&str, &str)]) -> StepId {
        let files = files.iter();
        let files = files.map(|(path, text)| (path.to_string(), text.to_string()));
        self.step(&files.collect(), &[])
    }

    /// A Step after `from`, with other content at `path`, or none.
    fn write(&mut self, from: &StepId, path: &str, text: Option<&str>) -> StepId {
        let mut files = self.files(from);
        match text {
            Some(text) => files.insert(path.into(), text.into()),
            None => files.remove(path),
        };
        self.step(&files, &[from])
    }

    /// Merges with only what `MergeBases` says that a merge reads.
    fn merge(&mut self, one: &StepId, other: &StepId) -> StepId {
        let mut heads = vec![one.clone(), other.clone()];
        heads.sort();
        let parents = |id: &StepId| self.0.parents(id);
        let ancestry = Ancestry::read(&heads, parents).unwrap();
        let bases = ancestry.merge_bases(parents).unwrap();
        let bases = MergeBases::of(bases, parents).unwrap();
        let mut read = self.0.clone();
        read.trees.clear();
        for step in heads.iter().chain(bases.to_read()) {
            self.trees_under(self.0.steps[step].root_tree_id(), &mut read.trees);
        }
        let merged = plan(&read, &heads[..1], &heads[1..]);
        let reverse = plan(&read, &heads[1..], &heads[..1]);
        assert_eq!(merged.step(), reverse.step());
        for conflict in merged.conflicts().values() {
            let origins = conflict.references().unwrap().origins;
            assert!(origins.iter().all(|step| self.0.steps.contains_key(step)));
        }
        install(&mut self.0, &merged);
        merged.step().id().clone()
    }

    fn trees_under(&self, id: &TreeId, found: &mut BTreeMap<TreeId, Tree>) {
        let tree = &self.0.trees[id];
        found.insert(id.clone(), tree.clone());
        for entry in tree.entries() {
            if let Some(id) = entry.target().tree_id() {
                self.trees_under(id, found);
            }
        }
    }

    fn files(&self, step: &StepId) -> Files {
        let mut files = Files::new();
        let mut trees = vec![(self.0.steps[step].root_tree_id(), String::new())];
        while let Some((id, prefix)) = trees.pop() {
            let entries = self.0.trees[id].entries();
            assert!(
                prefix.is_empty() || !entries.is_empty(),
                "{prefix} is empty"
            );
            for entry in entries {
                let path = joined(&prefix, entry.name().as_str());
                if let Some(id) = entry.target().tree_id() {
                    trees.push((id, path));
                    continue;
                }
                let file = entry.target().file_id();
                let text = file.map_or(CONFLICT.into(), |id| {
                    String::from_utf8(self.0.files[id].clone()).unwrap()
                });
                files.insert(path, text);
            }
        }
        files
    }
}

#[test]
fn sides_that_resolved_a_conflict_alike_do_not_conflict_again() {
    let mut history = History::default();
    let start = history.start(&[("a", "0")]);
    let one = history.write(&start, "a", Some("1"));
    let other = history.write(&start, "a", Some("2"));
    let conflicted = history.merge(&one, &other);
    let mut files = history.files(&conflicted);
    assert_eq!(files["a"], CONFLICT);
    files.insert("a".into(), "2".into());
    let here = history.step(&files, &[&conflicted]);
    files.insert("b".into(), "new".into());
    let there = history.step(&files, &[&conflicted]);
    let merged = history.merge(&here, &there);
    assert_eq!(history.files(&merged), files);
}

/// No checkout can hold an empty folder.
#[test]
fn a_folder_is_merged_file_by_file_and_goes_with_the_last_one() {
    let mut history = History::default();
    let start = history.start(&[("d/x", "0"), ("d/y", "0"), ("keep", "")]);
    let without_x = history.write(&start, "d/x", None);
    let without_y = history.write(&start, "d/y", None);
    let without = history.write(&without_x, "d/y", None);
    let changed = history.write(&start, "d/x", Some("1"));
    let added = history.write(&start, "d/new", Some("new"));
    let mut expect = |one: &StepId, other: &StepId, left: &[(&str, &str)]| {
        let merged = history.merge(one, other);
        let left = left.iter().chain(&[("keep", "")]);
        let left = left.map(|(path, text)| (path.to_string(), text.to_string()));
        assert_eq!(history.files(&merged), left.collect());
        merged
    };
    expect(&without_x, &without_y, &[]);
    expect(&without, &added, &[("d/new", "new")]);
    let conflicted = expect(&without, &changed, &[("d/x", CONFLICT)]);

    let objects = &mut history.0;
    let deleted = objects.conflicts.iter().map(|(id, conflict)| {
        let sides = conflict.0["sides"].as_array().unwrap().iter();
        let mut absent = sides.filter(|side| side["values"][0]["value"]["kind"] == "absent");
        let term = absent.next().unwrap()["termId"].as_str().unwrap();
        (id.clone(), ObjectId::parse(term).unwrap())
    });
    let limits = GraphMergeLimits::default();
    let resolved = resolve_terms(objects, &conflicted, &deleted.collect(), limits).unwrap();
    // Goes back on the Step that added the only file left.
    let only_new = history.write(&added, "d/x", None);
    let only_new = history.write(&only_new, "d/y", None);
    let (objects, own) = (&history.0, Some(&start));
    let reverted = plan_replay(
        objects,
        None,
        &added,
        own,
        &only_new,
        true,
        policy(),
        limits,
    );
    for bundle in [resolved, reverted.unwrap()] {
        let root = bundle.step.root_tree_id();
        let root = bundle.trees.iter().find(|tree| tree.id() == root).unwrap();
        let names: Vec<_> = root
            .entries()
            .iter()
            .map(|entry| entry.name().as_str())
            .collect();
        assert_eq!(names, ["keep"]);
        assert!(bundle.trees.iter().all(|tree| !tree.entries().is_empty()));
    }
}

#[test]
fn a_child_and_its_parents_each_take_the_work_of_main_again_and_again() {
    let mut history = History::default();
    let mut main = history.start(&[("src/main", "0"), ("src/boss", "0")]);
    let mut boss = main.clone();
    // Files that main never had, made on the way down.
    let mut dad = history.write(&boss, "src/dad", Some("0"));
    let mut kid = history.write(&dad, "kid", Some("0"));
    for round in ["1", "2", "3"] {
        main = history.write(&main, "src/main", Some(round));
        boss = history.write(&boss, "src/boss", Some(round));
        dad = history.write(&dad, "dad", Some(round));
        kid = history.write(&kid, "kid", Some(round));
        boss = history.merge(&main, &boss);
        dad = history.merge(&main, &dad);
        dad = history.merge(&boss, &dad);
        kid = history.merge(&main, &kid);
        kid = history.merge(&boss, &kid);
        // The child also changes what its parents made, and they go on.
        let by_kid = format!("{round} by kid");
        kid = history.write(&kid, "src/dad", Some(&by_kid));
        boss = history.write(&boss, "src/boss", Some("last"));
        dad = history.merge(&kid, &dad);
        boss = history.merge(&dad, &boss);
        let expected = [
            ("dad", round),
            ("kid", round),
            ("src/boss", "last"),
            ("src/dad", &by_kid),
            ("src/main", round),
        ];
        let expected = expected.map(|(path, text)| (path.to_owned(), text.to_owned()));
        assert_eq!(history.files(&boss), Files::from(expected), "round {round}");
    }
}

#[test]
fn only_what_both_sides_changed_since_they_crossed_conflicts() {
    let mut history = History::default();
    let start = history.start(&[("a", "a"), ("b", "b"), ("c", "c")]);
    let one = history.write(&start, "a", Some("a of one"));
    let one = history.write(&one, "new", Some("new"));
    let other = history.write(&start, "b", Some("b of other"));
    let left = history.write(&one, "left", Some("left"));
    let left = history.merge(&left, &other);
    let right = history.write(&other, "right", Some("right"));
    let right = history.merge(&right, &one);
    let expect = |history: &mut History, left: &StepId, right: &StepId, path: &str, text| {
        let merged = history.merge(left, right);
        let mut files = history.files(&merged);
        assert_eq!(files.remove(path).as_deref(), text, "{path}");
        assert!(files.values().all(|text| text != CONFLICT), "{files:?}");
    };
    for path in ["a", "b", "c", "new"] {
        let changed = history.write(&left, path, Some("2"));
        let deleted = history.write(&left, path, None);
        let both = history.write(&right, path, Some("3"));
        expect(&mut history, &changed, &right, path, Some("2"));
        expect(&mut history, &deleted, &right, path, None);
        expect(&mut history, &changed, &both, path, Some(CONFLICT));
        expect(&mut history, &deleted, &both, path, Some(CONFLICT));
        // Moved by one side, and changed or not by the other.
        let text = history.files(&left)[path].clone();
        let moved = history.write(&deleted, "moved", Some(&text));
        expect(&mut history, &moved, &right, path, None);
        let merged = history.merge(&moved, &both);
        assert_eq!(history.files(&merged)[path], CONFLICT);
    }
}

#[test]
fn what_the_bases_do_not_agree_on_is_left_to_the_sides() {
    let mut history = History::default();
    let start = history.start(&[("a", "0"), ("from", "text"), ("d/x", "0"), ("d/y", "0")]);
    let mut one = history.write(&start, "a", Some("1"));
    let mut other = history.write(&start, "a", Some("2"));
    // Each moves the same file elsewhere.
    for (side, to) in [(&mut one, "to one"), (&mut other, "to other")] {
        *side = history.write(side, "from", None);
        *side = history.write(side, to, Some("text"));
    }
    // One deletes the folder in which the other works.
    one = history.write(&one, "d/x", None);
    one = history.write(&one, "d/y", None);
    other = history.write(&other, "d/x", Some("2"));
    let kept = [("a", "3"), ("to one", "text"), ("d/x", "2"), ("d/y", "0")];
    let kept = Files::from(kept.map(|(path, text)| (path.to_owned(), text.to_owned())));
    let resolve = |history: &mut History, name: &str, change: &[(&str, Option<&str>)]| {
        let mut files = kept.clone();
        files.insert(name.into(), name.into());
        for (path, text) in change {
            files.remove(*path);
            files.extend(text.map(|text| (path.to_string(), text.to_owned())));
        }
        history.step(&files, &[&one, &other])
    };
    let left = resolve(&mut history, "left", &[]);
    let right = resolve(&mut history, "right", &[]);
    let merged = history.merge(&left, &right);
    let mut expected = kept.clone();
    expected.extend(["left", "right"].map(|name| (name.to_owned(), name.to_owned())));
    assert_eq!(history.files(&merged), expected);

    let change = [
        ("a", Some("4")),
        ("to one", None),
        ("to other", Some("text")),
    ];
    let right = resolve(&mut history, "right", &change);
    let merged = history.merge(&left, &right);
    // The file that each kept under its own name is in neither lost.
    for path in ["a", "to one", "to other"] {
        expected.insert(path.into(), CONFLICT.into());
    }
    assert_eq!(history.files(&merged), expected);

    let right = resolve(&mut history, "right", &[("d/y", Some("5"))]);
    let merged = history.merge(&left, &right);
    assert_eq!(history.files(&merged)["d/y"], CONFLICT);
    assert_eq!(history.files(&merged)["d/x"], "2");
}

/// Every merge of these reads the ones before it, up to a bound: past it, the
/// answer is a Conflict and no error.
#[test]
fn sides_that_cross_each_time_are_still_merged() {
    let mut history = History::default();
    let start = history.start(&[]);
    let mut sides = ["left", "right"].map(|side| history.write(&start, side, Some("0")));
    for round in 0..100 {
        // Each takes the other, and changes its own file again.
        let both = ["left", "right"].map(|side| (side.into(), round.to_string()));
        let both = Files::from(both);
        if round < 60 {
            let merged = history.merge(&sides[0], &sides[1]);
            assert_eq!(history.files(&merged), both);
        }
        sides = ["left", "right"].map(|side| {
            let mut files = both.clone();
            files.insert(side.into(), (round + 1).to_string());
            history.step(&files, &[&sides[0], &sides[1]])
        });
    }
    let merged = history.merge(&sides[0], &sides[1]);
    let expected = ["left", "right"].map(|side| (side.into(), CONFLICT.into()));
    assert_eq!(history.files(&merged), Files::from(expected));
}
