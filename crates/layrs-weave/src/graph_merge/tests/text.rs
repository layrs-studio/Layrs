//! Files that several sides changed, merged by their lines.
use super::super::text::as_base;
use super::lazy::snapshot;
use super::*;

const TEN: &str = "0\n1\n2\n3\n4\n5\n6\n7\n8\n9\n";

pub(super) struct Random(pub(super) u64);

impl Random {
    pub(super) fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 33) as usize % limit
    }
}

/// A history of one file.
#[derive(Default)]
struct History(MergeObjects);

impl History {
    fn step(&mut self, text: impl AsRef<[u8]>, parents: &[&StepId]) -> StepId {
        self.named("a folder/any name", text, parents)
    }
    fn named(&mut self, name: &str, text: impl AsRef<[u8]>, parents: &[&StepId]) -> StepId {
        let parents: Vec<_> = parents.iter().map(|id| (*id).clone()).collect();
        let files = BTreeMap::from([(name.to_owned(), text.as_ref().to_vec())]);
        snapshot(&mut self.0, &files, &parents)
    }
    fn merge(&mut self, one: &StepId, other: &StepId) -> GraphMergePlan {
        let [one, other] = [one, other].map(std::slice::from_ref);
        let merged = plan(&self.0, one, other);
        assert_eq!(merged.step(), plan(&self.0, other, one).step());
        let receipt = merged.accepted_receipt(context()).unwrap();
        assert!(receipt.lens_executions.is_empty());
        install(&mut self.0, &merged);
        merged
    }
    /// The one file of `step`.
    fn text(&self, step: &Step) -> String {
        let mut target = self.0.trees[step.root_tree_id()].entries()[0].target();
        while let Some(folder) = target.tree_id() {
            target = self.0.trees[folder].entries()[0].target();
        }
        let file = target.file_id().expect("a file");
        String::from_utf8(self.0.files[file].clone()).unwrap()
    }
    /// The one Conflict of `plan`, shown as `git` does: the texts between the blocks,
    /// and for each block those of the base and of both sides.
    fn shown(&self, plan: &GraphMergePlan) -> Vec<String> {
        let [conflict] = plan.open_conflicts()[..] else {
            panic!("one conflict");
        };
        assert!(conflict.0["lensPin"].is_null());
        let files = Files::new(&self.0.files, None, usize::MAX);
        conflict.validate_payload(&files).unwrap();
        let text = |id: &Value| {
            let id = FileId::parse(id.as_str().unwrap()).unwrap();
            String::from_utf8(self.0.files[&id].clone()).unwrap()
        };
        let segments = conflict.0["segments"].as_array().unwrap().iter();
        let shown = segments.map(|segment| {
            let mut blocks = conflict.0["blocks"].as_array().unwrap().iter();
            let Some(block) = blocks.find(|block| block["blockId"] == segment["blockId"]) else {
                return text(&segment["objectId"]);
            };
            let texts = |key: &str| {
                let values = block[key].as_array().unwrap().iter();
                let mut texts: Vec<_> = values.map(|v| text(&v["value"]["objectId"])).collect();
                texts.sort();
                texts.concat()
            };
            format!("{}|{}", texts("baseValues"), texts("sideValues"))
        });
        shown.collect()
    }
}

#[test]
fn only_the_lines_that_both_sides_changed_are_in_conflict() {
    let mut history = History::default();
    let base = history.step(TEN, &[]);
    let one = history.step(TEN.replace('2', "one").replace('9', "end"), &[&base]);
    let other = history.step(TEN.replace('2', "other").replace('7', "seven"), &[&base]);
    let merged = history.merge(&one, &other);
    let expected = ["0\n1\n", "2\n|one\nother\n", "3\n4\n5\n6\nseven\n8\nend\n"];
    assert_eq!(history.shown(&merged), expected);

    let conflict = merged.open_conflicts()[0];
    let sides = conflict.0["sides"].as_array().unwrap().iter();
    let terms: Vec<_> = sides.map(|side| side["termId"].as_str().unwrap()).collect();
    let files = Files::new(&history.0.files, None, usize::MAX);
    // Only the lines in the blocks are compared.
    let in_block = "2\none\nother\n".len() as u64;
    assert_eq!(conflict.validate_payload(&files), Ok(in_block));
    let marked = |sides| String::from_utf8(conflict.marked_text(&files, sides).unwrap()).unwrap();
    let expected = |[(a, one), (b, other)]: [(&str, &str); 2]| {
        let block = format!("<<<<<<< {a}\n{one}\n=======\n{other}\n>>>>>>> {b}\n");
        format!("0\n1\n{block}3\n4\n5\n6\nseven\n8\nend\n")
    };
    let shown = marked([(terms[0], "a"), (terms[1], "b")]);
    let mut lines = [("a", "one"), ("b", "other")];
    if shown.contains("a\nother") {
        lines = [("a", "other"), ("b", "one")];
    }
    assert_eq!(shown, expected(lines));
    let shown = marked([(terms[1], "b"), (terms[0], "a")]);
    assert_eq!(shown, expected([lines[1], lines[0]]));

    // Resolving the block gives the whole file.
    let block = &conflict.0["blocks"][0];
    let [id, term] = [&block["blockId"], &block["baseValues"][0]["termId"]]
        .map(|id| ObjectId::parse(id.as_str().unwrap()).unwrap());
    let choice = BTreeMap::from([(id, ConflictBlockResolution::SelectTerm(term))]);
    let choices = BTreeMap::from([(conflict.id(), choice)]);
    let choices = ConflictChoices::Blocks(&choices);
    let limits = GraphMergeLimits::default();
    let resolved = resolve_conflicts(&history.0, None, merged.step().id(), choices, limits);
    let resolved = resolved.unwrap();
    let chunk = resolved
        .chunks
        .iter()
        .find(|chunk| chunk.bytes().starts_with(b"0\n1\n2\n3"));
    assert_eq!(
        chunk.unwrap().bytes(),
        b"0\n1\n2\n3\n4\n5\n6\nseven\n8\nend\n"
    );
}

/// The bases of sides that crossed are merged by lines too: what they agree on is
/// not changed by anyone.
#[test]
fn sides_that_crossed_merge_as_with_one_base() {
    let mut history = History::default();
    let start = history.step(TEN, &[]);
    let one = history.step(TEN.replace('1', "one"), &[&start]);
    let other = history.step(TEN.replace('8', "other"), &[&start]);
    let both = TEN.replace('1', "one").replace('8', "other");
    let left = history.step(both.replace('3', "left"), &[&one, &other]);
    let right = history.step(both.replace('6', "right"), &[&one, &other]);
    let merged = history.merge(&left, &right);
    assert_eq!(merged.merge_bases().len(), 2);
    assert_eq!(
        history.text(merged.step()),
        both.replace('3', "left").replace('6', "right")
    );

    // A block of them has no base: several do.
    let right = history.step(
        both.replace('3', "right").replace('6', "clean"),
        &[&one, &other],
    );
    let merged = history.merge(&left, &right);
    let shown = history.shown(&merged);
    assert_eq!(shown[1], "|left\nright\n");
    assert!(shown[2].contains("clean"));
    // They are not needed to check it, whatever their size.
    let conflict = merged.open_conflicts()[0];
    let needed = conflict.payload_file_ids().unwrap();
    let named = conflict.references().unwrap().files;
    assert_eq!(named.difference(&needed).count(), 2);
    let mut files = history.0.files.clone();
    files.retain(|id, _| needed.contains(id));
    let files = Files::new(&files, None, usize::MAX);
    conflict.validate_payload(&files).unwrap();

    // The bases conflict: each side resolved it.
    let one = history.step(TEN.replace('1', "one"), &[&start]);
    let other = history.step(TEN.replace('1', "two"), &[&start]);
    let left = history.step(TEN.replace('1', "one"), &[&one, &other]);
    let right = history.step(
        TEN.replace('1', "one").replace('8', "right"),
        &[&one, &other],
    );
    let merged = history.merge(&left, &right);
    assert_eq!(
        history.text(merged.step()),
        TEN.replace('1', "one").replace('8', "right")
    );
    let right = history.step(TEN.replace('1', "two"), &[&one, &other]);
    let merged = history.merge(&left, &right);
    assert_eq!(history.shown(&merged)[1], "|one\ntwo\n");
}

/// Each version of the block has it, in another place, and so has each resolution: with
/// both versions in the base, each side would remove one of two.
#[test]
fn a_line_that_two_resolutions_of_a_conflict_keep_is_not_lost() {
    let mut history = History::default();
    let text = |lines: &str| format!("start\n1\n2\n{lines}end\n");
    let start = history.step(text(""), &[]);
    let one = history.step(text("a\nkept\nb\n"), &[&start]);
    let other = history.step(text("c\nkept\nd\n"), &[&start]);
    let recorded = history.merge(&one, &other).step().id().clone();
    for parents in [&[&one, &other][..], &[&recorded]] {
        let settled = text("a\nkept\nb\nc\nd\n");
        let left = history.step(&settled, parents);
        let right = history.step(text("a\nb\nc\nkept\nd\n"), parents);
        let merged = history.merge(&left, &right);
        let shown = ["start\n1\n2\na\n", "|b\nc\nkept\nkept\nb\nc\n", "d\nend\n"];
        assert_eq!(history.shown(&merged), shown);
        // Settled alike, it is no conflict any more.
        let edited = settled.replace("start", "edited");
        let right = history.step(&edited, parents);
        let merged = history.merge(&left, &right);
        assert_eq!(history.text(merged.step()), edited);
    }
}

/// A conflict between ancestors is another one than that of the text they started from,
/// even when they settled it by keeping its versions.
#[test]
fn opposed_choices_over_three_ancestors_are_in_conflict() {
    for choices in [["one", "other", "third"], ["first", "second", "third"]] {
        // The order of the ancestors is that of their IDs. The last starts are no texts.
        for start in ["a", "b", "c", "d", "\0a", "\0b", "\0c", "\0d"] {
            let mut history = History::default();
            let text = |line: &str, end: &str| format!("{start}\n1\n2\n{line}\n3\n4\n{end}\n");
            let base = history.step(text("0", "5"), &[]);
            let versions = ["one", "other"].map(|line| history.step(text(line, "5"), &[&base]));
            let settled =
                choices.map(|line| history.step(text(line, "5"), &[&versions[0], &versions[1]]));
            for (one, other) in [(0, 1), (0, 2), (1, 2)] {
                for end in ["5", "left"] {
                    let left = history.step(text(choices[one], end), &settled.each_ref());
                    let right = history.step(text(choices[other], "5"), &settled.each_ref());
                    let merged = history.merge(&left, &right);
                    let conflicts = merged.open_conflicts().len();
                    assert_eq!(conflicts, 1, "{choices:?} {start:?} {one} {other} {end}");
                }
            }
        }
    }
}

#[test]
fn a_base_has_a_line_of_its_own_for_each_conflict() {
    let sides: [&[u8]; 2] = [
        b"a\none\nb\nc\nd\ne\nfirst\n",
        b"a\nother\nb\nc\nd\ne\nsecond\n",
    ];
    let pieces = layrs_lens_text::merge(b"a\nb\nc\nd\ne\n", sides);
    let base = as_base(&pieces, sides, "name");
    assert_eq!(base, b"a\n\0name 1\nb\nc\nd\ne\n\0name 3\n");
}

/// Histories of one line, without the engine: who holds what, and what a merge makes of
/// it. A conflict is unlike anything else.
#[derive(Default)]
struct Model {
    /// The parents of each step, those before it that it holds, and its line.
    steps: Vec<(Vec<usize>, BTreeSet<usize>, usize)>,
    conflicts: usize,
}

impl Model {
    fn step(&mut self, parents: &[usize], line: usize) -> usize {
        let mut parents = parents.to_vec();
        parents.sort();
        let is_same = |step: &(Vec<usize>, _, usize)| step.0 == parents && step.2 == line;
        if let Some(same) = self.steps.iter().position(is_same) {
            return same;
        }
        let older = parents.iter().flat_map(|parent| &self.steps[*parent].1);
        let held = older.chain(&parents).copied().collect();
        self.steps.push((parents, held, line));
        self.steps.len() - 1
    }
    /// The last steps that both hold.
    fn bases(&self, one: usize, other: usize) -> Vec<usize> {
        let [one, other] = [one, other].map(|step| {
            let mut held = self.steps[step].1.clone();
            held.insert(step);
            held
        });
        let both: Vec<_> = one.intersection(&other).copied().collect();
        let is_last = |step: &&usize| !both.iter().any(|later| self.steps[*later].1.contains(step));
        both.iter().filter(is_last).copied().collect()
    }
    /// The line of a merge, or none.
    fn merge(&mut self, one: usize, other: usize) -> Option<usize> {
        let bases = self.bases(one, other);
        let mut base = bases[0];
        for next in &bases[1..] {
            let line = self.merge(base, *next).unwrap_or_else(|| {
                self.conflicts += 1;
                usize::MAX - self.conflicts
            });
            base = self.step(&[base, *next], line);
        }
        let [base, one, other] = [base, one, other].map(|step| self.steps[step].2);
        match () {
            _ if one == other || other == base => Some(one),
            _ if one == base => Some(other),
            _ => None,
        }
    }
}

#[test]
fn crossed_histories_merge_as_their_model() {
    let mut random = Random(1);
    let mut clean = 0;
    for case in 0..80 {
        let (mut history, mut model) = (History::default(), Model::default());
        // Every other one is of files that are no texts.
        let text = |line: usize| format!("{}1\n2\n{line}\n3\n4\n", ["", "\0"][case % 2]);
        let start = (history.step(text(0), &[]), model.step(&[], 0));
        let mut heads = [1, 2, 3].map(|_| {
            let line = random.below(4);
            (
                history.step(text(line), &[&start.0]),
                model.step(&[start.1], line),
            )
        });
        // Each of the next three joins all three, in an order of its own.
        for _ in 0..3 {
            heads = [0, 1, 2].map(|first| {
                let mut joined = heads[first].clone();
                for next in [1, 2] {
                    let other = &heads[(first + next) % 3];
                    let bases = model.bases(joined.1, other.1);
                    if bases.contains(&joined.1) || bases.contains(&other.1) {
                        continue;
                    }
                    let expected = model.merge(joined.1, other.1);
                    let merged = history.merge(&joined.0, &other.0);
                    let is_clean = merged.open_conflicts().is_empty();
                    assert_eq!(is_clean, expected.is_some(), "{case}: {bases:?}");
                    if let Some(line) = expected {
                        assert_eq!(history.text(merged.step()), text(line), "{case}");
                    }
                    clean += usize::from(is_clean && bases.len() > 2);
                    // Whoever settles a conflict keeps a version, or writes another.
                    let line = expected.unwrap_or_else(|| {
                        let [one, other] = [joined.1, other.1].map(|step| model.steps[step].2);
                        [one, other, random.below(4)][random.below(3)]
                    });
                    let step = history.step(text(line), &[&joined.0, &other.0]);
                    joined = (step, model.step(&[joined.1, other.1], line));
                }
                joined
            });
        }
    }
    assert!(clean > 100, "{clean}");
}

/// Whoever settles a conflict here keeps both versions, and one of the two copies of a
/// line that both have: a merge of two such texts has all the lines, or is a conflict.
#[test]
fn two_resolutions_drawn_at_random_lose_no_line() {
    let mut random = Random(1);
    let text = |[start, end]: [&str; 2], lines: &[String]| {
        format!("{start}\n1\n2\n{}\n3\n4\n{end}\n", lines.join("\n"))
    };
    let mut clean = 0;
    for case in 0..200 {
        let mut history = History::default();
        let start = history.step("0\n1\n2\n3\n4\n5\n", &[]);
        let shared: Vec<_> = (0..=case % 3).map(|line| format!("both {line}")).collect();
        let versions = ["one", "other"].map(|name| {
            let mut lines = shared.clone();
            for line in 0..=random.below(4) {
                lines.insert(random.below(lines.len() + 1), format!("{name} {line}"));
            }
            lines
        });
        let bases = versions
            .each_ref()
            .map(|lines| history.step(text(["0", "5"], lines), &[&start]));
        let recorded = history.merge(&bases[0], &bases[1]).step().id().clone();
        let settled = [0, 1].map(|_| {
            let mut lines = versions.concat();
            for line in &shared {
                let copies = (0..lines.len()).filter(|at| lines[*at] == *line);
                let dropped = copies.collect::<Vec<_>>()[random.below(2)];
                lines.remove(dropped);
            }
            lines
        });
        for parents in [&[&bases[0], &bases[1]][..], &[&recorded]] {
            let left = history.step(text(["left", "5"], &settled[0]), parents);
            let right = history.step(text(["0", "right"], &settled[1]), parents);
            let merged = history.merge(&left, &right);
            if merged.open_conflicts().is_empty() {
                let result = history.text(merged.step());
                let has = |line: &String| result.lines().any(|other| other == line);
                assert!(settled[0].iter().all(has), "{case}: {settled:?} {result:?}");
                clean += 1;
            }
        }
    }
    assert!(clean > 100, "only {clean} merges without a conflict");
}

/// A base in conflict has a NUL where they conflict, and an ID of its own: a file with
/// the same bytes is no text, and is not one that nobody changed.
#[test]
fn a_file_like_a_base_in_conflict_is_another_one() {
    let mut objects = MergeObjects::default();
    let mut step = |[text, other]: [&str; 2], parents: &[&StepId]| {
        let files = [("text", text), ("other", other)];
        let files = files.map(|(name, text)| (name.to_owned(), text.as_bytes().to_vec()));
        let parents: Vec<_> = parents.iter().map(|id| (*id).clone()).collect();
        snapshot(&mut objects, &BTreeMap::from(files), &parents)
    };
    let start = step([TEN; 2], &[]);
    let [a, b, base] = ["a", "b", "\0"].map(|line| TEN.replace('2', line));
    let bases = [&a, &b].map(|text| step([text, TEN], &[&start]));
    let parents = [&bases[0], &bases[1]];
    let left = step([&base, &base], &parents);
    let right = step([&a, &TEN.replace('8', "edited")], &parents);
    let merged = plan(&objects, &[left], &[right]);
    let conflicts = merged.open_conflicts();
    assert_eq!(conflicts.len(), 2);
    for conflict in conflicts {
        assert_eq!(conflict.0["blocks"], json!([]));
    }
}

/// Else nothing in the Conflict would tell which one the result has.
#[test]
fn blocks_over_two_bases_need_these_to_have_one_executable_bit() {
    let mut objects = MergeObjects::default();
    let mut step = |text: &str, executable: bool, parents: &[&StepId]| {
        let entry = file(&mut objects, "script", text.as_bytes());
        let entry = TreeEntry::new(entry.name().clone(), entry.target().clone(), executable);
        let parents: Vec<_> = parents.iter().map(|id| (*id).clone()).collect();
        super::step(&mut objects, vec![entry], &parents)
    };
    let start = step(TEN, false, &[]);
    let one = step(&TEN.replace('1', "one"), false, &[&start]);
    let others = [false, true].map(|bit| step(&TEN.replace('8', "other"), bit, &[&start]));
    let sides = others.each_ref().map(|other| {
        [("left", true), ("right", false)]
            .map(|(text, bit)| [step(&TEN.replace('3', text), bit, &[&one, other])])
    });
    let blocks = sides.map(|[left, right]| {
        let merged = plan(&objects, &left, &right);
        let conflict = merged.conflicts.values().next().unwrap();
        assert_eq!(conflict.0["bases"].as_array().unwrap().len(), 2);
        conflict.0["blocks"].clone()
    });
    let value = &blocks[0][0]["sideValues"][0]["value"];
    assert_eq!(value["executable"], json!(true));
    assert_eq!(blocks[1], json!([]));
}

#[test]
fn a_file_that_both_sides_add_is_merged_without_base() {
    let mut history = History::default();
    let base = history.named("other", "", &[]);
    let one = history.step(TEN, &[&base]);
    let other = history.step(TEN.replace('5', "five"), &[&base]);
    let merged = history.merge(&one, &other);
    assert_eq!(history.shown(&merged)[1], "|5\nfive\n");
}

#[test]
fn more_than_two_sides_merge_while_nothing_conflicts() {
    let mut history = History::default();
    let base = history.step(TEN, &[]);
    let sides = [('0', "a"), ('4', "b"), ('8', "c")];
    let sides = sides.map(|(from, to)| history.step(TEN.replace(from, to), &[&base]));
    let merged = plan(&history.0, &sides[..1], &sides[1..]);
    install(&mut history.0, &merged);
    let all = TEN.replace('0', "a").replace('4', "b").replace('8', "c");
    assert_eq!(history.text(merged.step()), all);
    let last = history.step(TEN.replace('0', "other"), &[&base]);
    let merged = plan(&history.0, &sides[..2], &[last]);
    let conflict = merged.open_conflicts()[0];
    assert_eq!(conflict.0["sides"].as_array().unwrap().len(), 3);
    assert_eq!(conflict.0["blocks"], json!([]));
}

#[test]
fn what_is_not_a_text_or_not_utf8_has_no_blocks() {
    let mut history = History::default();
    let latin = |text: &str| [text.as_bytes(), b"\xe9\n"].concat();
    let base = history.step(latin(TEN), &[]);
    let one = history.step(latin(&TEN.replace('0', "one")), &[&base]);
    let other = history.step(latin(&TEN.replace('5', "five")), &[&base]);
    let merged = history.merge(&one, &other);
    let both = latin(&TEN.replace('0', "one").replace('5', "five"));
    assert_eq!(merged.files.values().next(), Some(&both));
    let other = history.step(latin(&TEN.replace('0', "other")), &[&base]);
    let merged = history.merge(&one, &other);
    assert_eq!(history.shown(&merged).len(), 0);
    let binary = |text: &str| [text.as_bytes(), b"\0"].concat();
    let base = history.step(binary(TEN), &[]);
    let one = history.step(binary(&TEN.replace('0', "one")), &[&base]);
    let other = history.step(binary(&TEN.replace('5', "five")), &[&base]);
    let merged = history.merge(&one, &other);
    assert_eq!(history.shown(&merged).len(), 0);
}

/// A Conflict by blocks is merged again as any other one, until a part of it is
/// resolved.
#[test]
fn a_conflict_by_blocks_merges_with_a_third_version() {
    let mut history = History::default();
    let base = history.step(TEN, &[]);
    let one = history.step(TEN.replace('2', "one"), &[&base]);
    let other = history.step(TEN.replace('2', "other"), &[&base]);
    let merged = history.merge(&one, &other);
    let third = history.step(TEN.replace('8', "third"), &[&base]);
    let again = history.merge(merged.step().id(), &third);
    let conflict = again.open_conflicts()[0];
    assert_eq!(conflict.0["sides"].as_array().unwrap().len(), 3);
}

/// A Conflict that both sides settled is, as a base, its text with markers: what they
/// agree on is not in conflict again.
#[test]
fn sides_that_settled_a_conflict_are_merged_by_lines() {
    let mut history = History::default();
    let base = history.step(TEN, &[]);
    let one = history.step(TEN.replace(['1', '8'], "one"), &[&base]);
    let other = history.step(TEN.replace(['1', '8'], "two"), &[&base]);
    let conflicted = history.merge(&one, &other);
    // One block of two is resolved before both sides go on.
    let conflict = conflicted.open_conflicts()[0];
    let id = |value: &Value| ObjectId::parse(value.as_str().unwrap()).unwrap();
    let block = id(&conflict.0["blocks"][0]["blockId"]);
    let term = id(&conflict.0["sides"][0]["termId"]);
    let choice = BTreeMap::from([(block, ConflictBlockResolution::SelectTerm(term))]);
    let choices = BTreeMap::from([(conflict.id(), choice)]);
    let choices = ConflictChoices::Blocks(&choices);
    let limits = GraphMergeLimits::default();
    let step = conflicted.step().id();
    let partial = resolve_conflicts(&history.0, None, step, choices, limits).unwrap();
    blocks::install_bundle(&mut history.0, &partial);

    for start in [step, partial.step.id()] {
        let settled = TEN.replace(['1', '8'], "same");
        let left = history.step(settled.replace('4', "left"), &[start]);
        let right = history.step(settled.replace('6', "right"), &[start]);
        let merged = history.merge(&left, &right);
        let both = settled.replace('4', "left").replace('6', "right");
        assert_eq!(history.text(merged.step()), both);

        let left = history.step(TEN.replace('1', "left"), &[start]);
        let right = history.step(TEN.replace('1', "right").replace('6', "clean"), &[start]);
        let merged = history.merge(&left, &right);
        let shown = history.shown(&merged);
        assert_eq!(shown[1], "|left\nright\n");
        assert!(shown[2].contains("clean"));
    }
}

/// What a base holds once merged may be longer than what a merge can read.
#[test]
fn a_base_in_conflict_without_room_for_its_text_leaves_the_file_in_conflict() {
    let mut history = History::default();
    let long = TEN.repeat(200);
    let base = history.step(&long, &[]);
    let [one, other] = ["one", "two"].map(|line| history.step(long.replace('5', line), &[&base]));
    let conflicted = history.merge(&one, &other).step().id().clone();
    let settled = long.replace('5', "same");
    let [left, right] = [("1", "left"), ("8", "right")]
        .map(|(line, new)| history.step(settled.replacen(line, new, 1), &[&conflicted]));
    let with_room = |max_input_bytes| {
        let limits = GraphMergeLimits {
            max_input_bytes,
            ..GraphMergeLimits::default()
        };
        let [left, right] = [&left, &right].map(std::slice::from_ref);
        merge(&history.0, left, right, policy(), limits)
    };
    // The least with which the history can be read.
    let (mut less, mut least) = (0, GraphMergeLimits::default().max_input_bytes);
    assert!(with_room(least).unwrap().open_conflicts().is_empty());
    while less + 1 < least {
        let most = less + (least - less) / 2;
        match with_room(most) {
            Ok(_) => least = most,
            Err(error) => {
                assert_eq!(error, GraphMergeError::Limit("input bytes"));
                less = most;
            }
        }
    }
    let merged = with_room(least).unwrap();
    let [conflict] = merged.open_conflicts()[..] else {
        panic!("one conflict");
    };
    assert_eq!(conflict.0["blocks"], json!([]));
}

/// Unless it says one, the bit that the versions agree on.
#[test]
fn a_text_written_for_a_conflict_keeps_the_executable_bit() {
    let mut objects = MergeObjects::default();
    let mut step = |text: &str, executable: bool, parents: &[StepId]| {
        let entry = file(&mut objects, "script", text.as_bytes());
        let entry = TreeEntry::new(entry.name().clone(), entry.target().clone(), executable);
        super::step(&mut objects, vec![entry], parents)
    };
    let base = step("0", false, &[]);
    let changed = [
        step("left", true, std::slice::from_ref(&base)),
        step("right", false, &[base]),
    ];
    // Without a base, nothing tells which one is a change.
    let added = [step("left", true, &[]), step("right", false, &[])];
    for (sides, agreed) in [(changed, Some(true)), (added, None)] {
        let [left, right] = sides.each_ref().map(std::slice::from_ref);
        let merged = plan(&objects, left, right);
        install(&mut objects, &merged);
        let conflict = merged.open_conflicts()[0].id();
        let bit = |executable| {
            let bytes = b"both".to_vec();
            let replacement = ConflictReplacement { bytes, executable };
            let choices = BTreeMap::from([(conflict.clone(), replacement)]);
            let choices = ConflictChoices::Replacements(&choices);
            let limits = GraphMergeLimits::default();
            let step = merged.step().id();
            let resolved = resolve_conflicts(&objects, None, step, choices, limits);
            resolved.map(|bundle| bundle.trees[0].entries()[0].executable())
        };
        assert_eq!([Some(true), Some(false)].map(bit), [Ok(true), Ok(false)]);
        match agreed {
            Some(agreed) => assert_eq!(bit(None), Ok(agreed)),
            None => assert!(matches!(bit(None), Err(GraphMergeError::Unsupported(_)))),
        }
    }
}

/// The text to edit is that of `git`, with the line ends of the file.
#[test]
fn the_markers_end_as_the_lines_of_the_file() {
    let mut history = History::default();
    let text = |line: &str| TEN.replace('5', line).replace('\n', "\r\n");
    let base = history.step(text("5"), &[]);
    let [one, other] = ["one", "other"].map(|line| history.step(text(line), &[&base]));
    let merged = history.merge(&one, &other);
    let conflict = merged.open_conflicts()[0];
    let terms = conflict.0["sides"].as_array().unwrap().iter();
    let terms: Vec<_> = terms.map(|side| side["termId"].as_str().unwrap()).collect();
    let files = Files::new(&history.0.files, None, usize::MAX);
    let shown = conflict.marked_text(&files, [(terms[0], "a"), (terms[1], "b")]);
    let shown = String::from_utf8(shown.unwrap()).unwrap();
    assert!(shown.contains("4\r\n<<<<<<< a\r\no"));
    assert!(shown.contains("\r\n=======\r\no"));
    assert!(shown.contains("\r\n>>>>>>> b\r\n6\r\n"));
}

/// What the Conflict names is counted as it is.
#[test]
fn a_large_text_is_in_conflict_by_blocks() {
    let mut history = History::default();
    let large = format!("{}\n", "a".repeat(1 << 20)).repeat(12);
    let base = history.step(format!("{TEN}{large}"), &[]);
    let sides = ["one", "other"].map(|line| {
        let text = format!("{}{large}", TEN.replace('1', line));
        history.step(text, &[&base])
    });
    let merged = history.merge(&sides[0], &sides[1]);
    assert_eq!(history.shown(&merged)[1], "1\n|one\nother\n");
}

/// What does not fit in the result is a Conflict: the rest still merges.
#[test]
fn a_text_that_the_result_has_no_room_for_is_a_conflict() {
    let mut objects = MergeObjects::default();
    let large = format!("{TEN}{}", "more\n".repeat(40_000));
    let versions = [("0", "4"), ("a", "4"), ("0", "b")].map(|(first, fifth)| {
        let blocks = format!("{first}{fifth}\n1\n2\n3\n4\n").repeat(200);
        let text = |text: &str| {
            text.replacen('0', first, 1)
                .replacen('4', fifth, 1)
                .into_bytes()
        };
        BTreeMap::from([
            ("blocks".to_owned(), blocks.into_bytes()),
            ("large".to_owned(), text(&large)),
            ("small".to_owned(), text(TEN)),
        ])
    });
    let base = snapshot(&mut objects, &versions[0], &[]);
    let [a, b] = [1, 2].map(|i| snapshot(&mut objects, &versions[i], std::slice::from_ref(&base)));
    let limits = GraphMergeLimits {
        max_output_bytes: 100_000,
        ..GraphMergeLimits::default()
    };
    let merged = merge(&objects, &[a], &[b], policy(), limits).unwrap();
    let root = &merged.trees[merged.step().root_tree_id()];
    let conflicts = merged.open_conflicts();
    assert!(conflicts.iter().all(|open| open.0["blocks"] == json!([])));
    assert_eq!(conflicts.len(), 2);
    assert!(root.entries()[2].target().file_id().is_some());
}

/// A result is stored as a capture of the same file stores it.
#[test]
fn a_large_result_is_made_of_the_chunks_of_a_capture() {
    let mut history = History::default();
    let large = format!("{TEN}{}", "a longer line\n".repeat(200_000));
    let base = history.step(&large, &[]);
    let one = history.step(large.replacen('0', "one", 1), &[&base]);
    let other = history.step(large.replacen('5', "five", 1), &[&base]);
    let bundle = history.merge(&one, &other).installation_bundle().unwrap();
    let manifest = &bundle.file_manifests[0];
    assert_eq!(manifest.chunking(), &fixed_chunking(manifest.byte_length()));
    assert_eq!(manifest.chunks().len(), 3);
    assert_eq!(bundle.chunks.len(), 3);
}

#[test]
fn a_reverted_change_conflicts_only_where_a_later_one_is() {
    let mut history = History::default();
    let start = history.step(TEN, &[]);
    let changed = TEN.replace('1', "one").replace('8', "eight");
    let change = history.step(&changed, &[&start]);
    let latest = history.step(changed.replace("one", "later"), &[&change]);
    let revert = |history: &History, latest| {
        let limits = GraphMergeLimits::default();
        plan_replay(
            &history.0,
            None,
            &change,
            None,
            latest,
            true,
            policy(),
            limits,
        )
        .unwrap()
    };
    let reverted = revert(&history, &latest);
    let blocks = reverted.open_conflicts()[0].0["blocks"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(blocks, 1);
    let latest = history.step(changed.replace('4', "later"), &[&change]);
    let reverted = revert(&history, &latest);
    assert_eq!(
        reverted.chunks[0].bytes(),
        TEN.replace('4', "later").as_bytes()
    );
}
