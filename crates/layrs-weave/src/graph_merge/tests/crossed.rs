//! Merges of whole histories, those of sides that took the same work apart and
//! so have several merge bases. Each must give what `git` gives on the same one.
use super::text::Random;
use super::*;

/// The content of a file that is one line, and of one in Conflict.
pub(super) type Files = BTreeMap<String, String>;
pub(super) const CONFLICT: &str = "in conflict";

#[derive(Default)]
pub(super) struct History(pub(super) MergeObjects);

impl History {
    pub(super) fn step(&mut self, files: &Files, parents: &[&StepId]) -> StepId {
        let files = files.iter();
        let files = files.map(|(path, text)| (path.clone(), text.clone().into_bytes()));
        let mut parents: Vec<_> = parents.iter().map(|id| (*id).clone()).collect();
        parents.sort();
        lazy::snapshot(&mut self.0, &files.collect(), &parents)
    }

    pub(super) fn start(&mut self, files: &[(&str, &str)]) -> StepId {
        let files = files.iter();
        let files = files.map(|(path, text)| (path.to_string(), text.to_string()));
        self.step(&files.collect(), &[])
    }

    /// A Step after `from`, with other content at `path`, or none.
    pub(super) fn write(&mut self, from: &StepId, path: &str, text: Option<&str>) -> StepId {
        let mut files = self.files(from);
        match text {
            Some(text) => files.insert(path.into(), text.into()),
            None => files.remove(path),
        };
        self.step(&files, &[from])
    }

    /// `step` with every file executable.
    pub(super) fn executable(&mut self, step: &StepId) -> StepId {
        let step = self.0.steps[step].clone();
        let root = self.executable_in(step.root_tree_id());
        let step = Step::new(step.parent_step_ids().to_vec(), root).unwrap();
        self.0.steps.insert(step.id().clone(), step.clone());
        step.id().clone()
    }

    fn executable_in(&mut self, folder: &TreeId) -> TreeId {
        let mut entries = self.0.trees[folder].entries().to_vec();
        for entry in &mut entries {
            let inside = entry.target().tree_id().cloned();
            let inside = inside.map(|id| TreeEntryTarget::tree(self.executable_in(&id)));
            let is_file = inside.is_none();
            let target = inside.unwrap_or(entry.target().clone());
            *entry = TreeEntry::new(entry.name().clone(), target, is_file);
        }
        let tree = Tree::new(entries).unwrap();
        self.0.trees.insert(tree.id().clone(), tree.clone());
        tree.id().clone()
    }

    /// What `MergeBases` and `RenameMerge` say that a merge reads.
    pub(super) fn read(&self, heads: &[StepId]) -> MergeObjects {
        let parents = |id: &StepId| self.0.parents(id);
        let ancestry = Ancestry::read(heads, parents).unwrap();
        let bases = ancestry.merge_bases(parents).unwrap();
        let bases = MergeBases::of(heads, bases, parents).unwrap();
        let mut read = self.0.clone();
        read.trees.clear();
        let moved = RenameMerge::of(self.0.conflicts.values());
        let moved = moved
            .iter()
            .flat_map(|of| of.bases().iter().chain(of.sides()));
        for step in heads.iter().chain(bases.to_read()).chain(moved) {
            self.trees_under(self.0.steps[step].root_tree_id(), true, &mut read.trees);
        }
        let entries = read.trees.values().flat_map(Tree::entries);
        let open: BTreeSet<_> = entries
            .filter_map(|entry| entry.target().conflict_id())
            .collect();
        read.conflicts.retain(|id, _| open.contains(id));
        read
    }

    pub(super) fn merge(&mut self, one: &StepId, other: &StepId) -> StepId {
        self.merge_within(Default::default(), &[one, other])
    }

    /// Merges with only what `read` gives, and what it asks for of the history.
    pub(super) fn merge_within(&mut self, limits: GraphMergeLimits, heads: &[&StepId]) -> StepId {
        let mut heads: Vec<_> = heads.iter().map(|id| (*id).clone()).collect();
        heads.sort();
        let (read, mut source) = lazy::lazy(&self.read(&heads));
        source.past = self.0.clone();
        let plan = |heads| merge_from(&read, Some(&source), heads, policy(), limits).unwrap();
        let merged = plan([&heads[..1], &heads[1..]]);
        let reverse = plan([&heads[1..], &heads[..1]]);
        assert_eq!(merged.step(), reverse.step());
        for conflict in merged.conflicts().values() {
            let origins = conflict.references().unwrap().origins;
            assert!(origins.iter().all(|step| self.0.steps.contains_key(step)));
        }
        install(&mut self.0, &merged);
        let open = merged.open_conflicts().into_iter().map(PlannedConflict::id);
        assert_eq!(open.collect::<BTreeSet<_>>(), self.open(merged.step().id()));
        merged.step().id().clone()
    }

    /// Takes `step` back on `target`.
    pub(super) fn revert(&mut self, step: &StepId, target: &StepId) -> StepId {
        let limits = GraphMergeLimits::default();
        let reverted = plan_replay(&self.0, None, step, None, target, true, policy(), limits);
        let reverted = reverted.unwrap();
        blocks::install_bundle(&mut self.0, &reverted);
        reverted.step.id().clone()
    }

    /// The Conflicts that a Step holds itself, not in a version of another one.
    fn open(&self, step: &StepId) -> BTreeSet<ConflictId> {
        let mut trees = BTreeMap::new();
        self.trees_under(self.0.steps[step].root_tree_id(), false, &mut trees);
        let entries = trees.values().flat_map(Tree::entries);
        let open = entries.filter_map(|entry| entry.target().conflict_id());
        open.cloned().collect()
    }

    /// Those in the versions of the Conflicts too, if asked.
    fn trees_under(&self, id: &TreeId, versions: bool, found: &mut BTreeMap<TreeId, Tree>) {
        let tree = &self.0.trees[id];
        found.insert(id.clone(), tree.clone());
        for entry in tree.entries() {
            if let Some(id) = entry.target().tree_id() {
                self.trees_under(id, versions, found);
            }
            if let Some(id) = entry.target().conflict_id().filter(|_| versions) {
                for id in self.0.conflicts[id].references().unwrap().trees {
                    self.trees_under(&id, versions, found);
                }
            }
        }
    }

    fn is_open(&self, step: &StepId) -> bool {
        !self.open(step).is_empty()
    }

    pub(super) fn files(&self, step: &StepId) -> Files {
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

#[test]
fn sides_that_resolved_a_conflict_of_moved_files_apart_are_still_merged() {
    let mut history = History::default();
    let text = |path: &str, text: &str| Files::from([(path.to_owned(), text.to_owned())]);
    let start = history.start(&[("old", "text")]);
    let one = history.step(&text("one", "text"), &[&start]);
    let other = history.step(&text("other", "text"), &[&start]);
    let conflicted = history.merge(&one, &other);
    let here = history.step(&text("one", "text"), &[&conflicted]);
    let there = history.step(&text("other", "text"), &[&conflicted]);
    let merged = history.merge(&here, &there);
    let mut expected = text("one", CONFLICT);
    expected.extend(text("other", CONFLICT));
    assert_eq!(history.files(&merged), expected);
}

/// A folder that one side alone changed holds its part of the Conflict too.
#[test]
fn a_file_moved_to_another_folder_and_changed_is_resolved_by_either_side() {
    for sources in [&["a/same"][..], &["a/same", "b/same"]] {
        let mut history = History::default();
        let start = [
            ("a/one", "1"),
            ("a/same", "text"),
            ("b/same", "text"),
            ("b/two", "2"),
        ];
        let start = history.start(&start);
        let mut moved = history.write(&start, "b/new", Some("text"));
        for source in sources {
            moved = history.write(&moved, source, None);
        }
        let changed = history.write(&start, "a/same", Some("changed"));
        let merged = history.merge(&moved, &changed);
        let conflict = history.0.conflicts.values().next().unwrap();
        for term in conflict.document()["sides"].as_array().unwrap() {
            let [side, chosen] = [&term["provenance"]["stepId"], &term["termId"]];
            let side = StepId::parse(side.as_str().unwrap()).unwrap();
            let chosen = ObjectId::parse(chosen.as_str().unwrap()).unwrap();
            let chosen = BTreeMap::from([(conflict.id(), chosen)]);
            let resolved = resolve_terms(&history.0, &merged, &chosen, Default::default());
            let kept = history.0.steps[&side].root_tree_id();
            assert_eq!(resolved.unwrap().step.root_tree_id(), kept);
        }
    }
}

/// Half of it in another Conflict could neither be resolved nor published.
#[test]
fn an_open_conflict_of_moved_files_is_merged_whole_or_refused() {
    let mut history = History::default();
    let start = [("old/file", "1"), ("old/stays", "0"), ("other", "0")];
    let start = history.start(&start);
    let moved = history.write(&start, "old/file", None);
    let moved = history.write(&moved, "new/file", Some("1"));
    let changed = history.write(&start, "old/file", Some("2"));
    let open = history.merge(&moved, &changed);
    let file = |path: &str| (path.to_owned(), "0".to_owned());
    for (files, is_whole) in [
        (vec!["old/file", "old/stays", "other", "beside"], true),
        (vec!["old/file", "old/stays", "other", "new"], false),
        (vec!["old/file", "old/stays", "new"], false),
        (vec!["old", "other"], false),
    ] {
        let mut files: Files = files.into_iter().map(file).collect();
        files
            .entry("old/file".into())
            .and_modify(|text| *text = "1".into());
        let other = history.step(&files, &[&start]);
        let limits = GraphMergeLimits::default();
        let merged = merge(&history.0, &[other], &[open.clone()], policy(), limits);
        match merged {
            Ok(_) => assert!(is_whole, "{files:?}"),
            Err(GraphMergeError::Unsupported(_)) => assert!(!is_whole, "{files:?}"),
            Err(failed) => panic!("{failed}"),
        }
    }
}

/// The merges that resolved it have it in their base, as half of a folder.
#[test]
fn a_version_with_a_part_of_a_conflict_of_moved_files_is_not_kept() {
    let mut history = History::default();
    let file = |path: &str, text: &str| Files::from([(path.to_owned(), text.to_owned())]);
    let start = history.step(&file("in/old", "1"), &[]);
    let moved = history.step(&file("in/new/file", "1"), &[&start]);
    let changed = history.step(&file("in/old", "2"), &[&start]);
    let open = history.merge(&moved, &changed);
    let one = history.step(&file("in/new", "3"), &[&open]);
    let other = history.step(&file("in/new/file", "4"), &[&open]);
    let merged = history.merge(&one, &other);
    // A version that has that Conflict has only a mention of the half.
    let beside = history.step(&file("in", "5"), &[&start]);
    let around = history.merge(&merged, &beside);
    for (step, path, base_is_kept) in [(merged, "in/new", false), (around, "in", true)] {
        let conflict = history.0.entry_at(&step, path).unwrap().target();
        let conflict = &history.0.conflicts[conflict.conflict_id().unwrap()];
        for (role, is_kept) in [("bases", base_is_kept), ("sides", true)] {
            for term in conflict.document()[role].as_array().unwrap() {
                let chosen = ObjectId::parse(term["termId"].as_str().unwrap()).unwrap();
                let chosen = BTreeMap::from([(conflict.id(), chosen)]);
                match resolve_terms(&history.0, &step, &chosen, Default::default()) {
                    Err(GraphMergeError::Unsupported(_)) => assert!(!is_kept),
                    resolved => assert!(is_kept && resolved.is_ok()),
                }
            }
        }
    }
}

#[test]
fn a_moved_folder_conflicts_only_on_the_files_that_the_other_side_changed() {
    let mut history = History::default();
    let files = |files: &[(&str, &str)]| -> Files {
        let files = files.iter();
        files
            .map(|(path, text)| (path.to_string(), text.to_string()))
            .collect()
    };
    let start = history.start(&[("old/a", "a"), ("old/b", "b")]);
    let moved = history.step(&files(&[("new/a", "a"), ("new/b", "b")]), &[&start]);
    let changed = [("old/a", "changed"), ("old/b", "b"), ("old/c", "added")];
    let changed = history.step(&files(&changed), &[&start]);
    let merged = history.merge(&moved, &changed);
    let expected = [
        ("new/a", CONFLICT),
        ("new/b", "b"),
        ("old/a", CONFLICT),
        ("old/c", "added"),
    ];
    assert_eq!(history.files(&merged), files(&expected));

    // A side with no part in the conflict takes it as it is.
    let other = history.write(&start, "beside", Some("0"));
    let both = history.merge(&merged, &other);
    let mut expected = files(&expected);
    expected.insert("beside".into(), "0".into());
    assert_eq!(history.files(&both), expected);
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
    let mut start = vec![
        ("a", "0"),
        ("from/moved", "text"),
        ("d/x", "0"),
        ("d/y", "0"),
    ];
    let folders = [("from/stays", "0"), ("one/stays", "0"), ("two/stays", "0")];
    start.extend(folders);
    let start = history.start(&start);
    let mut one = history.write(&start, "a", Some("1"));
    let mut other = history.write(&start, "a", Some("2"));
    // Each moves the same file elsewhere.
    for (side, to) in [(&mut one, "one/moved"), (&mut other, "two/moved")] {
        *side = history.write(side, "from/moved", None);
        *side = history.write(side, to, Some("text"));
    }
    // One deletes the folder in which the other works.
    one = history.write(&one, "d/x", None);
    one = history.write(&one, "d/y", None);
    other = history.write(&other, "d/x", Some("2"));
    let kept = [
        ("a", "3"),
        ("one/moved", "text"),
        ("d/x", "2"),
        ("d/y", "0"),
    ];
    let kept = kept.into_iter().chain(folders);
    let kept: Files = kept
        .map(|(path, text)| (path.to_owned(), text.to_owned()))
        .collect();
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
        ("one/moved", None),
        ("two/moved", Some("text")),
    ];
    let right = resolve(&mut history, "right", &change);
    let merged = history.merge(&left, &right);
    // The file that each kept under its own name is in neither lost.
    for path in ["a", "one/moved", "two/moved"] {
        expected.insert(path.into(), CONFLICT.into());
    }
    assert_eq!(history.files(&merged), expected);

    let right = resolve(&mut history, "right", &[("d/y", Some("5"))]);
    let merged = history.merge(&left, &right);
    assert_eq!(history.files(&merged)["d/y"], CONFLICT);
    assert_eq!(history.files(&merged)["d/x"], "2");
}

/// Two sides that keep the same file, each at a place of its own, never merge
/// into none, nor into both.
#[test]
fn a_file_that_each_side_keeps_elsewhere_is_in_a_conflict() {
    let mut history = History::default();
    let places = ["one/file", "two/file"];
    // Each side merges both parents, and keeps the file at its place.
    let sides = |history: &mut History, parents: &[StepId; 2]| {
        let sides = places.map(|path| {
            let files = Files::from([(path.into(), "1".into())]);
            history.step(&files, &[&parents[0], &parents[1]])
        });
        let merged = history.merge(&sides[0], &sides[1]);
        let expected = places.map(|path| (path.into(), CONFLICT.into()));
        assert_eq!(history.files(&merged), Files::from(expected));
        sides
    };
    // The bases do not agree on what is in the file that both sides move.
    let start = history.start(&[("file", "0")]);
    let bases = ["1", "2"].map(|text| history.write(&start, "file", Some(text)));
    let moved = sides(&mut history, &bases);
    // Each takes the other then, and keeps its own place.
    sides(&mut history, &moved);
    // Each base has written the file at one place.
    let start = history.start(&[]);
    let bases = places.map(|path| history.write(&start, path, Some("1")));
    sides(&mut history, &bases);
    let step = |history: &mut History, files: &[(&str, &str)], parents: &[&StepId]| {
        let files = files.iter();
        let files = files.map(|(path, text)| (path.to_string(), text.to_string()));
        history.step(&files.collect(), parents)
    };
    let in_conflict = |paths: &[&str]| -> Files {
        let paths = paths.iter();
        paths
            .map(|path| (path.to_string(), CONFLICT.into()))
            .collect()
    };
    for (bases, sides, lost) in [
        // One has a folder at the place of the other, which wrote over its own.
        (
            [&[("one", "1")][..], &[("two", "1")]],
            [
                &[("one", "1"), ("two/file", "3")][..],
                &[("one", "2"), ("two", "1")],
            ],
            &["one", "two"][..],
        ),
        // No base had all the copies.
        (
            [
                &[("more", "1"), ("one", "1")],
                &[("one", "1"), ("two", "1")],
            ],
            [&[("more", "1"), ("one", "1")], &[("two", "1")]],
            &["more", "one", "two"],
        ),
    ] {
        let bases = bases.map(|files| step(&mut history, files, &[&start]));
        let sides = sides.map(|files| step(&mut history, files, &[&bases[0], &bases[1]]));
        let merged = history.merge(&sides[0], &sides[1]);
        assert_eq!(history.files(&merged), in_conflict(lost));
    }
    let bases = ["one", "two"].map(|path| history.write(&start, path, Some("1")));
    let parents = [&bases[0], &bases[1]];
    let one = step(&mut history, &[("one", "1")], &parents);
    // A conflict that comes with a side does not have the file.
    let open = ["2", "3"].map(|text| history.write(&bases[0], "one", Some(text)));
    let open = history.merge(&open[0], &open[1]);
    let open = history.merge(&open, &bases[1]);
    let merged = history.merge(&one, &open);
    assert_eq!(history.files(&merged), in_conflict(&["one", "two"]));
    // It is the same file if one of them is executable.
    let base = history.executable(&bases[1]);
    let [plain, other] =
        ["one", "two"].map(|path| step(&mut history, &[(path, "1")], &[&bases[0], &base]));
    let other = history.executable(&other);
    let merged = history.merge(&plain, &other);
    assert_eq!(history.files(&merged), in_conflict(&["one", "two"]));
    // Two of three heads keep it.
    let two = step(&mut history, &[("two", "1")], &parents);
    let all = [("beside", "4"), ("one", "1"), ("two", "1")];
    let all = step(&mut history, &all, &parents);
    let merged = plan(&history.0, &[one, two], &[all]);
    install(&mut history.0, &merged);
    let mut expected = in_conflict(&["one", "two"]);
    expected.insert("beside".into(), "4".into());
    assert_eq!(history.files(merged.step().id()), expected);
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

/// Two of three people have a file that the third never saw, and what the last ancestor of
/// all has does not tell what they made of it.
#[test]
fn a_file_that_two_of_three_sides_got_later_is_not_there_twice() {
    for before in [None, Some("0")] {
        let mut history = History::default();
        let start = history.start(&[("beside", "0")]);
        let start = history.write(&start, "file", before);
        let shared = history.write(&start, "file", Some("1"));
        let third = history.write(&start, "beside", Some("1"));
        let mut moved = |to: &str| {
            let files = [("beside", "0"), (to, "1")];
            let files = files.map(|(path, text)| (path.to_owned(), text.to_owned()));
            history.step(&Files::from(files), &[&shared])
        };
        let [one, other] = ["one", "other"].map(&mut moved);
        let gone = history.write(&shared, "file", None);
        let kept = history.write(&shared, "own", Some("1"));
        for (second, is_open) in [(&other, true), (&gone, true), (&kept, false)] {
            let two = history.merge(&one, second);
            assert_eq!(history.is_open(&two), is_open);
            let merged = history.merge_within(Default::default(), &[&one, second, &third]);
            let files = history.files(&merged);
            let expected = if is_open { CONFLICT } else { "1" };
            assert_eq!(files["one"], expected, "{before:?}");
            assert_eq!(files["beside"], "1");
        }
    }
}

/// One of three people took back what they had given to another. The third, who never saw
/// it, wrote the same: nobody took that back, whatever the order of the three.
#[test]
fn what_one_of_three_sides_wrote_alone_is_not_lost() {
    let text = "1\n2\n3\n4\n5\n6\n7\n8\n";
    let cases = [
        (None, text.to_owned()),
        (Some(text), text.replace("2\n", "2\nnew\n")),
        (Some(text), text.replace("2\n", "")),
        (Some(text), text.replace("2\n3\n", "3\n2\n")),
    ];
    // Nothing else, or a line of their own further on.
    let far = [["8", "8"], ["6", "six"], ["8", "eight"]];
    for (before, after) in &cases {
        for (n, is_far) in (0..16).map(|n| (n, n % 2 > 0)) {
            let edit = |at: usize, text: &str| match is_far {
                true => text.replace(far[at][0], far[at][1]),
                false => text.to_owned(),
            };
            let mut history = History::default();
            let start = history.start(&[("beside", "0")]);
            let start = history.write(&start, "file", *before);
            let shared = history.write(&start, "file", Some(after));
            let kept = history.write(&shared, "own", Some("1"));
            let kept = history.write(&kept, "file", Some(&edit(1, after)));
            let gone = before.map(|text| edit(2, text));
            let gone = history.write(&shared, "file", gone.as_deref());
            let alone = history.write(&start, "beside", Some(&n.to_string()));
            let alone = history.write(&alone, "file", Some(after));
            let merged = history.merge_within(Default::default(), &[&kept, &gone, &alone]);
            let file = history.files(&merged)["file"].clone();
            let expected = [
                edit(1, &edit(2, after)),
                edit(1, after),
                CONFLICT.to_owned(),
            ];
            assert!(expected.contains(&file), "{n}: {file:?}");
        }
    }
}

/// However many they are, heads that all have the same two ancestors read one merge of them.
#[test]
fn many_heads_over_two_bases_are_merged() {
    let mut history = History::default();
    let start = history.start(&[("beside", "0")]);
    let [one, other] = ["one", "other"].map(|name| history.write(&start, name, Some("1")));
    let both = history.merge(&one, &other);
    let mut expected = history.files(&both);
    let heads = [0; 12].map(|_| {
        let own = format!("own{}", expected.len());
        expected.insert(own.clone(), "1".into());
        let head = history.write(&one, &own, Some("1"));
        history.merge(&head, &other)
    });
    let merged = history.merge_within(Default::default(), &heads.each_ref());
    assert_eq!(history.files(&merged), expected);
}

/// Two of three people moved a file into a folder, or removed it, that the third has: what
/// was moved there is in the conflict of this folder.
#[test]
fn a_file_moved_into_a_folder_in_conflict_is_merged_with_many_heads() {
    let mut history = History::default();
    let start = [("a", "1"), ("b", "0"), ("folder/a", "1")];
    let start = history.start(&start);
    let third = history.write(&start, "own", Some("1"));
    let mut step = |files: &[(&str, &str)], parent: &StepId| {
        let files = files
            .iter()
            .map(|(path, text)| (path.to_string(), text.to_string()));
        history.step(&files.collect(), &[parent])
    };
    let shared = step(&[("a", "1"), ("folder", "0")], &start);
    let moved = step(&[("folder/b", "1")], &shared);
    let gone = step(&[("a", "1")], &shared);
    let merged = history.merge_within(Default::default(), &[&moved, &gone, &third]);
    assert_eq!(history.files(&merged)["folder"], CONFLICT);
}

/// The lines of a text, and which of two is first. A text without any is one too.
fn told_by(text: Option<&String>) -> BTreeSet<[&str; 2]> {
    let lines = || text.into_iter().flat_map(|text| text.lines());
    let until = |(at, line)| lines().take(at + 1).map(move |first| [first, line]);
    let told = lines().enumerate().flat_map(until);
    told.chain(text.map(|_| ["", ""])).collect()
}

/// The Steps on the way to `head`, which has no merge in it, from the last one.
fn way_to(history: &History, head: &StepId) -> Vec<StepId> {
    let parent = |step: &StepId| history.0.parents(step).unwrap().pop();
    std::iter::successors(Some(head.clone()), parent).collect()
}

/// The last Step on `way` that wrote or removed a line of the file at `path`, if `fact` is
/// on one, or that turned the two lines that it is on.
fn chosen_by<'w>(
    history: &History,
    way: &'w [StepId],
    path: &str,
    fact: &[&str; 2],
) -> Option<&'w StepId> {
    let [first, then] = *fact;
    let tells = |step: &StepId| {
        let files = history.files(step);
        let told = told_by(files.get(path));
        [told.contains(fact), told.contains(&[then, first])]
    };
    let has_chosen = |pair: &&[StepId]| match [tells(&pair[0]), tells(&pair[1])] {
        [[now, _], [before, _]] if first == then => now != before,
        [now, before] => now == [true, false] && before == [false, true],
    };
    way.windows(2).find(has_chosen).map(|pair| &pair[0])
}

/// Whether each line of `fact` that `step` put somewhere is in `given`, between the same two
/// lines as in `own`, but those that only one of both has: others went past it. If the other
/// line of `fact` is gone, they have no order any more.
fn are_still_beside(
    history: &History,
    step: &StepId,
    path: &str,
    fact: &[&str; 2],
    [own, given]: [&str; 2],
) -> bool {
    let before = history.0.parents(step).unwrap().pop().unwrap();
    let [now, before] = [step, &before].map(|step| history.files(step)[path].clone());
    let put = layrs_lens_text::changed_lines(now.as_bytes(), before.as_bytes());
    let lines: Vec<_> = now.lines().collect();
    let mut put = put.into_iter().flat_map(|range| &lines[range]);
    let beside = |text: &str, other: &str, line: &str| {
        let in_both = text
            .lines()
            .filter(|line| other.lines().any(|other| other == *line));
        let lines: Vec<_> = [""].into_iter().chain(in_both).chain([""]).collect();
        let places = lines.windows(3).filter(|lines| lines[1] == line);
        let places = places.map(|lines| [lines[0].to_owned(), lines[2].to_owned()]);
        places.collect::<BTreeSet<_>>()
    };
    let is_there = |line: &&str| given.lines().any(|other| other == *line);
    let have_order = fact.iter().all(is_there);
    put.all(|line| {
        let is_beside = || beside(own, given, line).is_subset(&beside(given, own, line));
        !fact.contains(line) || is_there(line) && (!have_order || is_beside())
    })
}

/// Merges many heads at once, and two at a time in the same order. Where there is no
/// conflict, a head has lost, or got, only what one of the others changes, who knew what this
/// one chose there, or had the same order of lines. Gives the result, and whether two at a
/// time too are in conflict.
fn merge_many(history: &mut History, heads: &[StepId]) -> (StepId, bool) {
    let mut heads = heads.to_vec();
    heads.sort();
    let merged = history.merge_within(Default::default(), &heads.iter().collect::<Vec<_>>());
    let mut last = heads[0].clone();
    let is_open = heads[1..].iter().any(|head| {
        last = history.merge(&last, head);
        history.is_open(&last)
    });
    let given = history.files(&merged);
    let is_open_at = |files: &Files, path: &str| {
        let mut open = files.iter().filter(|(_, text)| *text == CONFLICT);
        open.any(|(open, _)| path == open || path.starts_with(&format!("{open}/")))
    };
    for head in &heads {
        let others = heads.iter().filter(|other| *other != head);
        let pairs = others.map(|other| (other, history.merge(head, other)));
        let pairs: Vec<_> = pairs.collect();
        let (own, way) = (history.files(head), way_to(history, head));
        let paths: BTreeSet<_> = own.keys().chain(given.keys()).collect();
        for path in paths.into_iter().filter(|path| !is_open_at(&given, path)) {
            let [has, gets] = [&own, &given].map(|files| told_by(files.get(path)));
            for changed in has.symmetric_difference(&gets) {
                let chosen = chosen_by(history, &way, path, changed);
                // What others wrote or moved gives an order that nobody chose.
                let texts = [&own, &given].map(|files| files.get(path).map_or("", String::as_str));
                let is_kept = |step| are_still_beside(history, step, path, changed, texts);
                let is_order = changed[0] != changed[1];
                if is_order && (gets.contains(changed) || chosen.is_none_or(is_kept)) {
                    continue;
                }
                let is_changed = |(other, pair): &(&StepId, StepId)| {
                    let changes = |step: &StepId| {
                        let files = history.files(step);
                        told_by(files.get(path)).contains(changed) != has.contains(changed)
                    };
                    let is_open = is_open_at(&history.files(pair), path);
                    // Two people who chose the same order made one change, as in `git`.
                    let has_it = |step: &StepId| {
                        is_order && told_by(history.files(step).get(path)).contains(changed)
                    };
                    let way = way_to(history, other);
                    let knows = |chosen| way.iter().any(|step| step == chosen || has_it(step));
                    changes(if is_open { other } else { pair }) && chosen.is_none_or(knows)
                };
                assert!(
                    pairs.iter().any(is_changed),
                    "{path}: {changed:?} of {own:?}, in {given:?}"
                );
            }
        }
    }
    if !history.is_open(&merged) {
        assert!(!is_open);
        assert_eq!(given, history.files(&last));
    }
    (merged, is_open)
}

/// Moves one of those lines, or some that follow each other.
fn move_some(random: &mut Random, lines: &mut Vec<&str>) {
    let line = random.below(lines.len());
    let most = [1, lines.len() - line][random.below(2)];
    let size = 1 + random.below(most);
    let moved: Vec<_> = lines.splice(line..line + size, []).collect();
    let to = random.below(lines.len() + 1);
    lines.splice(to..to, moved);
}

/// Writes, removes or moves some of those lines, or has `text` again.
fn edit<'t>(random: &mut Random, lines: &mut Vec<&'t str>, text: &'t str) {
    let line = random.below(lines.len().max(1));
    match random.below(8) {
        0 if line > 0 => lines.swap(line - 1, line),
        1 if !lines.is_empty() => drop(lines.remove(line)),
        2 => *lines = text.lines().collect(),
        3..=5 if !lines.is_empty() => move_some(random, lines),
        _ => lines.insert(line, ["6", "7"][random.below(2)]),
    }
}

/// Random histories of three or four heads: what each of them chose is in the result, or in a
/// conflict.
#[test]
fn many_heads_are_merged_as_two_at_a_time() {
    let mut random = Random(1);
    let (mut merged_ones, mut open_ones, mut unsure) = (0, 0, 0);
    for _ in 0..50 {
        let mut history = History::default();
        let long = "1\n2\n3\n4\n5\n8\n9\n10\n11\n12\n13\n14\n15\n16\n17\n18\n";
        let text = ["1\n2\n3\n4\n", long][random.below(2)];
        let start = history.start(&[("a", text), ("b", "0\n"), ("folder/a", text)]);
        let mut heads = vec![start.clone(); 3 + random.below(2)];
        let all = |lines: &[&str]| -> String {
            let lines = lines.iter().flat_map(|line| [line, "\n"]);
            lines.collect()
        };
        let paths = ["a", "b", "folder/a", "folder/b", "folder", "new"];
        // Or one file, where they all meet.
        let paths = &paths[..[1, 6][random.below(2)]];
        if random.below(2) == 0 {
            // Two people have the same from someone, and another wrote it alone, maybe in
            // several Steps. One of the two goes on.
            let mut lines = text.lines().collect();
            move_some(&mut random, &mut lines);
            let mut alone = history.write(&start, "alone", Some("0"));
            for _ in 0..random.below(3) {
                alone = history.write(&alone, "a", Some(&all(&lines)));
                edit(&mut random, &mut lines, text);
            }
            heads = [&start, &start, &alone]
                .map(|from| history.write(from, "a", Some(&all(&lines))))
                .to_vec();
            edit(&mut random, &mut lines, text);
            heads[1] = history.write(&heads[1], "a", Some(&all(&lines)));
        }
        // Few Steps, where each counts, or many.
        let steps = [3, 12][random.below(2)];
        for _ in 0..random.below(steps) {
            let at = random.below(heads.len());
            if random.below(3) == 0 {
                // Goes on from what someone else has.
                heads[at] = heads[random.below(heads.len())].clone();
            }
            let mut files = history.files(&heads[at]);
            let [from, to] = [0, 1].map(|_| paths[random.below(paths.len())]);
            // What someone else may write too, or takes back.
            let content = files.remove(from).unwrap_or_else(|| "0\n".into());
            let mut lines: Vec<_> = content.lines().collect();
            let to = match random.below(8) {
                0 => None,
                1 => Some(to),
                _ => {
                    edit(&mut random, &mut lines, text);
                    Some(from)
                }
            };
            if let Some(to) = to {
                files.retain(|path, _| !path.starts_with(&format!("{to}/")));
                files.retain(|path, _| !to.starts_with(&format!("{path}/")));
                files.insert(to.into(), all(&lines));
            }
            heads[at] = history.step(&files, &[&heads[at]]);
        }
        // Whatever the order of their IDs, they give the same, or a conflict.
        let mut given = BTreeSet::new();
        for order in ["1", "2", "3"] {
            let own = heads.iter().enumerate();
            let own = own.map(|(at, head)| history.write(head, &format!("own{at}"), Some(order)));
            let own: Vec<_> = own.collect();
            let (merged, is_open) = merge_many(&mut history, &own);
            if history.is_open(&merged) {
                open_ones += 1;
                unsure += usize::from(!is_open);
                continue;
            }
            merged_ones += 1;
            let mut files = history.files(&merged);
            files.retain(|path, _| !path.starts_with("own"));
            given.insert(files);
        }
        assert!(given.len() < 2, "{given:?}");
    }
    let counts = [merged_ones, open_ones, unsure];
    assert!(
        merged_ones > 50 && open_ones > 50 && unsure < 40,
        "{counts:?}"
    );
}

/// Two people each put the same part of a text before another one. Someone who has that from
/// the first then moves a line of it to the end: the place where the second has it is not
/// lost without a conflict, whatever the order of the three.
#[test]
fn a_part_that_one_of_three_sides_moved_alone_stays_whole() {
    let [one, other, end] = ["1\n2\nline\n3\n4\n", "5\n6\n7\n8\n9\n10\n", "11\n12\n"];
    for n in 0..8 {
        let mut history = History::default();
        let start = history.start(&[("file", &[other, one, end].concat())]);
        let turned = [one, other, end].concat();
        let shared = history.write(&start, "file", Some(&turned));
        let kept = history.write(&shared, "own", Some("1"));
        let moved = turned.replace("line\n", "") + "line\n";
        let moved = history.write(&shared, "file", Some(&moved));
        let alone = history.write(&start, "beside", Some(&n.to_string()));
        let alone = history.write(&alone, "file", Some(&turned));
        let (merged, _) = merge_many(&mut history, &[kept, moved, alone]);
        assert_eq!(history.files(&merged)["file"], CONFLICT);
    }
}

/// One removed a line alone. Of two others, who have that from someone else, one puts it
/// back further on: a removal counts wherever the line is.
#[test]
fn what_one_of_three_sides_removed_alone_is_not_back_elsewhere() {
    for n in 0..8 {
        let mut history = History::default();
        let start = [("file", "line\n1\n2\n3\n4\n"), ("beside", &n.to_string())];
        let start = history.start(&start);
        let shared = history.write(&start, "file", Some("1\n2\n3\n4\n"));
        let kept = history.write(&shared, "own", Some("1"));
        let back = history.write(&shared, "file", Some("1\n2\n3\nline\n4\n"));
        let alone = history.write(&start, "other", Some("1"));
        let alone = history.write(&alone, "file", Some("1\n2\n3\n4\n"));
        let merged = history.merge_within(Default::default(), &[&kept, &back, &alone]);
        assert_eq!(history.files(&merged)["file"], CONFLICT);
    }
}
