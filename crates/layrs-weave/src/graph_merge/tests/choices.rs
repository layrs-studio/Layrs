//! What a side chose is in the result or in a Conflict, whatever the bases have.
use super::crossed::{CONFLICT, Files, History};
use super::text::Random;
use super::*;

const FILE: &str = "folder/file";

/// What a file has, and whether it is executable.
type State = (Option<&'static str>, bool);

const WITH: State = (Some("1\n2\nline\n3\n4\n"), false);
const WITHOUT: State = (Some("1\n2\n3\n4\n"), false);

fn write(history: &mut History, from: &StepId, (text, executable): State) -> StepId {
    let step = history.write(from, FILE, text);
    match executable {
        true => history.executable(&step),
        false => step,
    }
}

/// Two people make the same change apart. Someone who has that of the first takes it back.
/// Gives what the second made and what that one made, which will be the bases, and a merge
/// of all.
fn taken_back(history: &mut History, before: State, after: State) -> [StepId; 3] {
    let start = history.start(&[("other", "0")]);
    let start = write(history, &start, before);
    let first = write(history, &start, after);
    let second = history.write(&start, "beside", Some("second"));
    let second = write(history, &second, after);
    let back = write(history, &first, before);
    let both = history.merge(&first, &second);
    let all = history.merge(&both, &back);
    [second, back, all]
}

#[test]
fn a_change_made_again_by_who_knows_that_it_was_taken_back_is_not_lost() {
    let [gone, plain, executable] = [(None, false), (Some("0"), false), (Some("0"), true)];
    let binary = [(Some("\0 1"), false), (Some("\0 2"), false)];
    for [before, after] in [
        [WITHOUT, WITH],
        [WITH, WITHOUT],
        [plain, gone],
        [gone, plain],
        [plain, executable],
        [executable, plain],
        binary,
    ] {
        let mut history = History::default();
        let [second, back, all] = taken_back(&mut history, before, after);
        let again = write(&mut history, &back, after);
        let again = history.merge(&again, &second);
        let merged = history.merge(&again, &all);
        assert_eq!(history.files(&merged)[FILE], CONFLICT, "{before:?}");
    }
}

/// Nor is it because someone who does not know of it wrote at the same place or beside.
#[test]
fn a_change_made_again_beside_a_later_one_is_not_lost() {
    let [with, without] = ["1\n2\nline\n3\n4\n", "1\n2\n3\n4\n"];
    for [before, after, later] in [
        [without, with, "1\nedit\n3\n4\n"],
        [without, with, "1\n2\nedit\n4\n"],
        [without, with, "1\n2\nother\n3\n4\n"],
        [with, without, "1\nedit\nline\n3\n4\n"],
        [with, without, "1\n2\nline\nedit\n4\n"],
        [with, without, "1\n2\nother\n3\n4\n"],
    ] {
        let mut history = History::default();
        let [second, back, all] =
            taken_back(&mut history, (Some(before), false), (Some(after), false));
        let again = history.write(&back, FILE, Some(after));
        let again = history.merge(&again, &second);
        let all = history.write(&all, FILE, Some(later));
        for [ours, theirs] in [[&again, &all], [&all, &again]] {
            let merged = history.merge(ours, theirs);
            assert_eq!(
                history.files(&merged)[FILE],
                CONFLICT,
                "{before:?} {later:?}"
            );
        }
    }
}

/// Nor because someone who does not know of it deleted the file, or moved it.
#[test]
fn a_change_made_again_in_a_file_deleted_or_moved_since_is_not_lost() {
    for [before, after] in [[WITHOUT, WITH], [WITH, WITHOUT]] {
        for moved in [None, before.0] {
            let mut history = History::default();
            let [second, back, all] = taken_back(&mut history, before, after);
            let again = write(&mut history, &back, after);
            let again = history.merge(&again, &second);
            let mut files = history.files(&all);
            files.remove(FILE);
            files.extend(moved.map(|text| ("moved".into(), text.into())));
            let all = history.step(&files, &[&all]);
            let merged = history.merge(&again, &all);
            assert_eq!(history.files(&merged)[FILE], CONFLICT, "{moved:?}");
        }
    }
}

/// Someone brings a project of their own, whose first Step has the file as they have it.
#[test]
fn the_first_step_of_a_project_chose_all_that_it_has() {
    let mut history = History::default();
    let [gone, plain] = [(None, false), (Some("0"), false)];
    let [second, back, all] = taken_back(&mut history, gone, plain);
    let brought = history.merge(&second, &back);
    let project = history.start(&[(FILE, "0")]);
    let both = history.merge(&brought, &project);
    let merged = history.merge(&both, &all);
    assert_eq!(history.files(&merged)[FILE], CONFLICT);
}

/// A merge without a conflict writes nothing: the change that was taken back stays so.
#[test]
fn what_a_merge_alone_brought_is_no_choice() {
    let mut history = History::default();
    let [second, back, all] = taken_back(&mut history, WITHOUT, WITH);
    let brought = history.merge(&second, &back);
    assert_eq!(history.files(&brought)[FILE], WITH.0.unwrap());
    let brought = history.write(&brought, "other", Some("1"));
    let brought = history.write(&brought, "other", Some("2"));
    let merged = history.merge(&brought, &all);
    assert_eq!(history.files(&merged)[FILE], WITHOUT.0.unwrap());
    // Unless nothing can tell: some of the history is not there.
    let heads = [brought, all];
    let read = history.read(&heads);
    let heads = [&heads[..1], &heads[1..]];
    let merged = merge_from(&read, None, heads, policy(), Default::default()).unwrap();
    assert_eq!(merged.open_conflicts().len(), 1);
}

/// Of three Steps at once too. Who settles what one of them has against another chooses.
#[test]
fn what_a_merge_of_three_steps_does_not_give_is_a_choice() {
    for is_settled in [false, true] {
        let mut history = History::default();
        let [second, back, all] = taken_back(&mut history, WITHOUT, WITH);
        let start = history.start(&[("other", "0")]);
        let start = write(&mut history, &start, WITHOUT);
        let third = is_settled.then_some("1\n2\nother\n3\n4\n");
        let heads = [(&second, None), (&back, None), (&start, third)];
        let heads = heads.map(|(head, text)| {
            let own = history.write(head, "own", Some(head.as_str()));
            text.map_or(own.clone(), |text| history.write(&own, FILE, Some(text)))
        });
        let [one, two, three] = &heads;
        let given = plan(&history.0, &heads[..1], &heads[1..]);
        install(&mut history.0, &given);
        let given = history.files(given.step().id())[FILE].clone();
        let expected = if is_settled {
            CONFLICT
        } else {
            WITH.0.unwrap()
        };
        assert_eq!(given, expected);
        // As `git` has it, in the merge itself.
        let of_three = history.step(&history.files(&second), &[one, two, three]);
        let merged = history.merge(&of_three, &all);
        let expected = if is_settled {
            CONFLICT
        } else {
            WITHOUT.0.unwrap()
        };
        assert_eq!(history.files(&merged)[FILE], expected);
    }
}

/// The one who removed it for good had it from the one who moved the other line.
#[test]
fn a_line_put_back_as_another_was_moved_is_not_lost() {
    let mut history = History::default();
    let start = history.start(&[(FILE, "a\nb\n")]);
    let mut write = |from: &StepId, text: &str| history.write(from, FILE, Some(text));
    let removed = write(&start, "a\n");
    let moved = write(&start, "p\nb\na\n");
    let back = write(&removed, "a\nb\n");
    let all = history.merge(&moved, &removed);
    let again = history.write(&all, FILE, Some("p\na\n"));
    let back = history.merge(&back, &moved);
    assert_eq!(history.files(&back)[FILE], "p\nb\na\n");
    let merged = history.merge(&again, &back);
    assert_eq!(history.files(&merged)[FILE], CONFLICT);
}

/// Which one of two equal lines the other side removed is not sure: what was removed after
/// the first may be before the last.
#[test]
fn a_line_removed_beside_an_equal_one_and_written_elsewhere_is_not_back() {
    let mut history = History::default();
    let start = history.start(&[(FILE, "a\na\n")]);
    let mut write = |from: &StepId, text: &str| history.write(from, FILE, Some(text));
    let one = write(&start, "a\na\np\n");
    let other = write(&start, "a\np\n");
    let both = write(&one, "a\nr\na\np\n");
    let without = write(&both, "r\na\np\n");
    let mut files = history.files(&both);
    files.insert(FILE.into(), "a\np\n".into());
    let settled = history.step(&files, &[&both, &other]);
    let elsewhere = history.write(&settled, FILE, Some("a\np\nr\n"));
    let without = history.merge(&without, &other);
    assert_eq!(history.files(&without)[FILE], "r\na\np\n");
    let merged = history.merge(&elsewhere, &without);
    assert_eq!(history.files(&merged)[FILE], CONFLICT);
}

/// `main`, a Room and a Room of that one: each goes on beside its own last line, far from
/// those of the others, and takes in what the others did. As in any code, some lines are
/// there many times.
#[test]
fn rooms_that_go_on_in_their_own_lines_are_never_in_conflict() {
    for (up, repeats) in [(true, false), (false, false), (true, true), (false, true)] {
        let mut history = History::default();
        let line_at = |line: usize| match line % 3 {
            1 if repeats => "}\n".into(),
            2 if repeats => "\n".into(),
            _ => format!("{line}\n"),
        };
        let mut text: Vec<_> = (0..80).map(line_at).collect();
        let start = history.start(&[(FILE, &text.concat())]);
        let mut rooms = [start.clone(), start.clone(), start];
        for round in 1..=6 {
            for (room, area) in rooms.iter_mut().zip([10, 35, 60]) {
                let line = if up { area + round } else { area - round };
                let new = match round % 2 {
                    1 if repeats => "}\n".into(),
                    _ => format!("{line} in {round}\n"),
                };
                let has = history.files(room)[FILE].clone();
                let mut has: Vec<_> = has.split_inclusive('\n').collect();
                has[line] = &new;
                *room = history.write(room, FILE, Some(&has.concat()));
                text[line] = new;
            }
            let [main, parent, child] = &mut rooms;
            *parent = history.merge(parent, main);
            *child = history.merge(child, main);
            *parent = history.merge(parent, child);
            let merged = &history.files(parent)[FILE];
            assert_eq!(*merged, text.concat(), "{up} {repeats} {round}");
        }
    }
}

/// The one who settled a block did not choose the rest of the file.
#[test]
fn a_settled_block_is_a_choice_in_its_own_lines_only() {
    let mut history = History::default();
    let mut lines: Vec<_> = (0..40).map(|line| format!("{line}\n")).collect();
    let mut with = |line: usize, new: &str| {
        lines[line] = format!("{new}\n");
        lines.concat()
    };
    let start = history.start(&[(FILE, &with(0, "0"))]);
    let one = history.write(&start, FILE, Some(&with(4, "one")));
    let ours = with(4, "ours");
    let ours = history.write(&one, FILE, Some(&ours));
    with(4, "4");
    let other = history.write(&start, FILE, Some(&with(34, "other")));
    let ours = history.merge(&ours, &other);
    let other = history.merge(&other, &one);
    with(4, "one");
    let theirs = history.write(&other, FILE, Some(&with(34, "theirs")));
    let kept = with(34, "kept");
    let other = history.write(&other, FILE, Some(&kept));
    let open = history.merge(&other, &theirs);
    assert_eq!(history.files(&open)[FILE], CONFLICT);
    let settled = history.write(&open, FILE, Some(&kept));
    let merged = history.merge(&settled, &ours);
    assert_eq!(history.files(&merged)[FILE], with(4, "ours"));
}

/// Both settled the same conflict, which is then the one ancestor that they have in common:
/// the line that one of them refused does not come back, not even beside a smaller block.
#[test]
fn what_each_made_of_one_conflict_is_a_choice() {
    for refused in [&["b\na\n", "b\n"][..], &["b\na\n"]] {
        let mut history = History::default();
        let start = history.start(&[(FILE, "a\nb\n")]);
        let one = history.write(&start, FILE, Some("b\na\n"));
        let other = history.write(&start, FILE, Some("a\nq\nb\n"));
        let open = history.merge(&one, &other);
        let mut settled = |texts: &[&str]| {
            let write = |step, text: &&str| history.write(&step, FILE, Some(text));
            texts.iter().fold(open.clone(), write)
        };
        let without = settled(refused);
        let with = settled(&["b\na\nq\nb\n", "a\nq\nb\n"]);
        let merged = history.merge(&without, &with);
        let conflict = history.0.entry_at(&merged, FILE).unwrap().target();
        let conflict = &history.0.conflicts[conflict.conflict_id().unwrap()];
        assert_eq!(conflict.0["blocks"], json!([]), "{refused:?}");
    }
}

/// The Step of a revert has one parent only: what there was to choose from is in its
/// Conflict.
#[test]
fn a_line_kept_against_a_revert_is_a_choice() {
    const PLAIN: &str = "1\n2\n3\n4\n";
    const KEPT: &str = "1\n2\nq\n3\n4\n";
    let mut history = History::default();
    let start = history.start(&[(FILE, PLAIN)]);
    let mut write = |from: &StepId, text| history.write(from, FILE, Some(text));
    let taken_back = write(&start, "1\n2\nz\n3\n4\n");
    let back = write(&taken_back, PLAIN);
    let one = write(&back, KEPT);
    let without = write(&one, PLAIN);
    let other = history.write(&back, "beside", Some("beside"));
    let other = history.write(&other, FILE, Some(KEPT));
    let both = history.merge(&one, &other);
    let both = history.merge(&both, &without);
    assert_eq!(history.files(&both)[FILE], PLAIN);
    let with = history.merge(&without, &other);
    let open = history.revert(&taken_back, &with);
    assert_eq!(history.files(&open)[FILE], CONFLICT);
    let kept = history.write(&open, FILE, Some(KEPT));
    let merged = history.merge(&kept, &both);
    assert_eq!(history.files(&merged)[FILE], CONFLICT);
}

/// A version of the history that is not there may be a choice; a damaged one refuses the
/// merge.
#[test]
fn a_damaged_version_of_the_history_is_not_one_that_is_not_there() {
    let mut history = History::default();
    let [second, back, all] = taken_back(&mut history, WITHOUT, WITH);
    let once = history.write(&back, FILE, Some("once"));
    let again = write(&mut history, &once, WITHOUT);
    let heads = [history.merge(&again, &second), all];
    let (read, mut source) = lazy::lazy(&history.read(&heads));
    source.past = history.0.clone();
    let once = FileId::from_bytes(b"once");
    source.corrupt.insert(once.clone());
    let heads = [&heads[..1], &heads[1..]];
    let merge = |source: &lazy::Counting| {
        merge_from(&read, Some(source), heads, policy(), Default::default())
    };
    let refused = merge(&source);
    assert!(matches!(refused, Err(GraphMergeError::Invalid(_))));
    source.files.remove(&once);
    assert_eq!(merge(&source).unwrap().open_conflicts().len(), 1);
}

/// Who settles a conflict chooses, also when they keep the version of one side as it is.
#[test]
fn a_conflict_settled_with_the_version_of_a_side_is_a_choice() {
    let mut history = History::default();
    let start = history.start(&[(FILE, "0")]);
    let one = history.write(&start, FILE, Some("1"));
    let other = history.write(&start, "beside", Some("other"));
    let back = history.write(&one, FILE, Some("0"));
    let back = history.merge(&back, &other);
    let third = history.write(&other, FILE, Some("3"));
    let recorded = history.merge(&third, &one);
    let mut files = history.files(&third);
    files.insert(FILE.into(), "1".into());
    for parents in [&[&third, &one][..], &[&recorded]] {
        let settled = history.step(&files, parents);
        let merged = history.merge(&settled, &back);
        assert_eq!(history.files(&merged)[FILE], CONFLICT);
    }
    // The same without a conflict.
    let brought = history.merge(&other, &one);
    let merged = history.merge(&brought, &back);
    assert_eq!(history.files(&merged)[FILE], "0");
}

/// Also of the lines beside those that differ from what the other side has: the versions of
/// the conflict are `p` and `0`, `q`.
#[test]
fn a_conflict_settled_beside_the_place_of_a_later_change_is_a_choice() {
    let mut history = History::default();
    let start = history.start(&[(FILE, "0\n")]);
    let mut write = |from: &StepId, text: &str| history.write(from, FILE, Some(text));
    let one = write(&start, "p\n");
    let other = write(&start, "0\nq\n");
    let back = write(&one, "p\n0\n");
    let mut files = history.files(&one);
    let settled = history.step(&files, &[&one, &other]);
    let settled = history.merge(&settled, &back);
    let both = history.merge(&back, &other);
    assert_eq!(history.files(&both)[FILE], "p\n0\nq\n");
    files.insert(FILE.into(), "later\n0\nq\n".into());
    let later = history.step(&files, &[&both]);
    let merged = history.merge(&settled, &later);
    assert_eq!(history.files(&merged)[FILE], CONFLICT);
}

/// The two bases do not have the lines in the same order.
#[test]
fn a_line_removed_after_another_was_moved_is_not_back() {
    let mut history = History::default();
    let start = history.start(&[(FILE, "0\n1\n")]);
    let mut write = |from: &StepId, text: &str| history.write(from, FILE, Some(text));
    let other = write(&start, "0\n1\n2\n");
    let without = write(&start, "0\n");
    let moved = write(&without, "1\n0\n");
    let [without, removed] = ["0\n", "1\n"].map(|text| write(&moved, text));
    let settled = history.step(&history.files(&other), &[&without, &other]);
    let removed = history.merge(&removed, &other);
    assert_eq!(history.files(&removed)[FILE], "1\n2\n");
    let merged = history.merge(&settled, &removed);
    assert_eq!(history.files(&merged)[FILE], CONFLICT);
}

/// One side changed one of the two, so that the other looks like it.
#[test]
fn a_line_removed_beside_one_that_is_there_twice_is_not_back() {
    let mut history = History::default();
    let start = history.start(&[(FILE, "0\n")]);
    let mut write = |from: &StepId, text: &str| history.write(from, FILE, Some(text));
    let after = write(&start, "0\ntwice\n");
    let before = write(&start, "twice\n0\n");
    let [alone, removed] = [&after, &before].map(|step| write(step, "twice\n"));
    let both = history.merge(&after, &before);
    let files = history.files(&both);
    assert_eq!(files[FILE], "twice\n0\ntwice\n");
    let settled = history.step(&files, &[&both, &alone]);
    let changed = history.write(&settled, FILE, Some("changed\n0\ntwice\n"));
    let removed = history.merge(&removed, &alone);
    let merged = history.merge(&changed, &removed);
    assert_eq!(history.files(&merged)[FILE], CONFLICT);
}

/// The limit has room for what is merged, not for all the versions of the history at once.
#[test]
fn a_large_file_has_as_many_versions_as_it_needs() {
    let mut history = History::default();
    let long = "a long line\n".repeat(10_000);
    let limits = GraphMergeLimits {
        max_input_bytes: 5 * long.len(),
        ..Default::default()
    };
    let [with, without] = [WITH, WITHOUT].map(|(text, _)| -> State {
        let text = format!("{}{long}", text.unwrap());
        (Some(String::leak(text)), false)
    });
    let [second, back, all] = taken_back(&mut history, without, with);
    let mut brought = history.merge(&second, &back);
    for n in 0..6 {
        let text = history.files(&brought)[FILE].clone();
        brought = history.write(&brought, FILE, Some(&format!("{text}{n}\n")));
    }
    let merged = history.merge_within(limits, &[&brought, &all]);
    let expected = without.0.unwrap().to_owned() + "0\n1\n2\n3\n4\n5\n";
    assert!(history.files(&merged)[FILE] == expected);
}

/// By who settled a conflict with an executable bit, or who saw another version. What the
/// file has and its bit are looked at apart.
#[test]
fn a_file_that_someone_chose_to_delete_is_not_back() {
    let mut history = History::default();
    let start = history.start(&[(FILE, "0")]);
    let beside = history.write(&start, "beside", Some("beside"));
    let gone = history.write(&start, FILE, None);
    let executable = write(&mut history, &start, (Some("0"), true));
    let settled = history.step(&history.files(&gone), &[&gone, &executable]);
    let again = history.write(&gone, FILE, Some("1"));
    let again = history.write(&again, FILE, None);
    for (deleted, bit) in [(settled, false), (again, true)] {
        let deleted = history.merge(&deleted, &beside);
        let back = write(&mut history, &gone, (Some("0"), bit));
        let back = history.merge(&back, &beside);
        let merged = history.merge(&deleted, &back);
        assert_eq!(history.files(&merged)[FILE], CONFLICT, "{bit}");
    }
}

/// So does each who settles a conflict that is one only because a choice would be lost.
#[test]
fn opposed_choices_on_a_choice_that_would_be_lost_are_in_conflict() {
    let mut history = History::default();
    let [second, back, all] = taken_back(&mut history, WITHOUT, WITH);
    let again = write(&mut history, &back, WITH);
    let again = history.merge(&again, &second);
    let open = history.merge(&again, &all);
    let [with, without] = [&again, &all].map(|kept| {
        let files = history.files(kept);
        history.step(&files, &[&open])
    });
    let merged = history.merge(&with, &without);
    assert_eq!(history.files(&merged)[FILE], CONFLICT);
}

/// Also when a merge changed the line next to it since then, and both are dropped.
#[test]
fn a_choice_next_to_a_line_that_a_merge_changed_since_is_not_lost() {
    let mut history = History::default();
    let start = history.start(&[(FILE, "1\n2\n")]);
    let mut write = |from: &StepId, name: &str, text: &str| history.write(from, name, Some(text));
    let beside = write(&start, "beside", "beside");
    let one = write(&start, FILE, "1\nline\n2\n");
    let next = write(&one, FILE, "1\nline\nnext\n2\n");
    let third = write(&start, FILE, "1\nthird\n2\n");
    let back = write(&next, FILE, "1\n2\n");
    let recorded = history.merge(&third, &one);
    let settled = history.write(&recorded, FILE, Some("1\nline\n2\n"));
    let [settled, back] = [history.merge(&settled, &next), back];
    let [settled, back] = [settled, back].map(|side| history.merge(&side, &beside));
    let merged = history.merge(&settled, &back);
    assert_eq!(history.files(&merged)[FILE], CONFLICT);
}

/// Who kept `x` against `y` chose it, and someone else made `z` of it since: over one base
/// this is the result, over several nothing tells it from a choice that would be lost.
#[test]
fn a_change_of_the_version_that_settled_a_conflict_is_one_over_several_bases() {
    let mut history = History::default();
    let start = history.start(&[(FILE, "0")]);
    let beside = history.write(&start, "beside", Some("beside"));
    let [x, y] = ["x", "y"].map(|text| history.write(&start, FILE, Some(text)));
    let recorded = history.merge(&x, &y);
    let settled = history.write(&recorded, FILE, Some("x"));
    let changed = history.write(&x, FILE, Some("z"));
    let later = [&settled, &changed].map(|side| history.merge(side, &beside));
    for (heads, bases, expected) in [([settled, changed], 1, "z"), (later, 2, CONFLICT)] {
        let ancestry = Ancestry::read(&heads, |id| history.0.parents(id)).unwrap();
        let found = ancestry.merge_bases(|id| history.0.parents(id)).unwrap();
        assert_eq!(found.len(), bases);
        let merged = history.merge(&heads[0], &heads[1]);
        assert_eq!(history.files(&merged)[FILE], expected);
    }
}

/// `main`, a Room and its children take the work of each other again and again. Each writes
/// a line of a file that all share and a file of their own, and takes back some of it: both
/// are always as this one left them last.
#[test]
fn rooms_are_never_in_conflict_with_their_own_work() {
    const PEOPLE: usize = 5;
    let mut random = Random(1);
    let mut crossed = 0;
    for round in 0..60 {
        let mut history = History::default();
        // The line and the file that each wrote, one after the other.
        let mut wrote = vec![vec![(1, 1)]; PEOPLE];
        let files = |wrote: &[Vec<(usize, usize)>], known: &[usize; PEOPLE]| {
            let (mut files, mut shared) = (Files::new(), String::new());
            for who in 0..PEOPLE {
                let (line, own) = wrote[who][known[who]];
                let line = (line > 0).then(|| format!("line {line} of {who}\n"));
                shared += &format!("{who}\nabove\n{}below {who}\n", line.unwrap_or_default());
                if own > 0 {
                    files.insert(format!("of {who}/file"), format!("{who} {own}"));
                }
            }
            files.insert("shared".into(), shared);
            files
        };
        let start = history.step(&files(&wrote, &[0; PEOPLE]), &[]);
        let mut rooms = vec![(start, [0; PEOPLE]); PEOPLE];
        for _ in 0..80 {
            let who = random.below(PEOPLE);
            let parent = usize::from(who > 1);
            let (to, from) = match random.below(4) {
                0 => {
                    wrote[who].push((random.below(3), random.below(3)));
                    let (head, known) = &mut rooms[who];
                    known[who] = wrote[who].len() - 1;
                    *head = history.step(&files(&wrote, known), &[head]);
                    continue;
                }
                1 => (who, 0),
                2 => (who, parent),
                _ => (parent, who),
            };
            let [mut into, (other, others)] = [to, from].map(|room| rooms[room].clone());
            let heads = [into.0.clone(), other.clone()];
            let ancestry = Ancestry::read(&heads, |id| history.0.parents(id)).unwrap();
            if into.0 == other || ancestry.precedes(&other, &into.0) {
                continue;
            }
            for (known, other) in into.1.iter_mut().zip(others) {
                *known = other.max(*known);
            }
            if ancestry.precedes(&into.0, &other) {
                into.0 = other;
            } else {
                into.0 = history.merge(&into.0, &other);
                let bases = ancestry.merge_bases(|id| history.0.parents(id)).unwrap();
                crossed += usize::from(bases.len() > 1);
                let merged = history.files(&into.0);
                assert_eq!(merged, files(&wrote, &into.1), "{round}: {to} {from}");
            }
            rooms[to] = into;
        }
    }
    assert!(crossed > 50, "{crossed}");
}

/// A file took the place of a folder, which came back. Taking back that Step is a conflict
/// on the folder, with nothing at the path of the file.
#[test]
fn a_file_refused_in_a_conflict_of_its_folder_is_not_back() {
    let mut history = History::default();
    let with = |extra: &[&str]| {
        let paths = extra
            .iter()
            .map(|path| (path.to_string(), format!("of {path}")));
        paths.collect::<Files>()
    };
    let start = history.step(&with(&[FILE]), &[]);
    let replaced = history.step(&with(&["folder"]), &[&start]);
    let folder = history.step(&with(&[FILE]), &[&replaced]);
    let gone = history.step(&with(&["other"]), &[&folder]);
    let back = history.step(&with(&["other", FILE]), &[&gone]);
    let also = history.step(&with(&[FILE, "beside"]), &[&folder]);
    let also = history.step(&with(&["beside"]), &[&also]);
    let has = history.merge(&gone, &also);
    let has = history.merge(&has, &back);
    assert_eq!(history.files(&has), with(&["other", "beside", FILE]));
    let without = history.merge(&back, &also);
    let open = history.revert(&replaced, &without);
    assert_eq!(history.files(&open)["folder"], CONFLICT);
    let refused = history.step(&with(&["other", "beside"]), &[&open]);
    let merged = history.merge(&refused, &has);
    assert_eq!(history.files(&merged)[FILE], CONFLICT);
}

/// Who settles such a conflict did not choose a file that all versions of the folder have.
#[test]
fn a_file_alike_in_all_versions_of_its_folder_is_no_choice() {
    let mut history = History::default();
    let with = |[first, last]: [&str; 2], beside: &str| {
        let text = format!("{first}\n2\n3\n4\n{last}\n");
        let folder = [(FILE, text), ("folder/beside", beside.to_owned())];
        Files::from(folder.map(|(path, text)| (path.to_owned(), text)))
    };
    let start = history.step(&with(["one", "five"], "old"), &[]);
    let replaced = history.start(&[("folder", "a file")]);
    let replaced = history.step(&history.files(&replaced), &[&start]);
    let folder = history.step(&with(["1", "5"], "new"), &[&replaced]);
    let first = history.step(&with(["one", "5"], "new"), &[&folder]);
    let last = history.step(&with(["1", "five"], "new"), &[&folder]);
    let one = history.step(&with(["two", "5"], "new"), &[&first]);
    let [one, other] = [history.merge(&one, &last), history.merge(&last, &first)];
    let open = history.revert(&replaced, &other);
    assert_eq!(history.files(&open)["folder"], CONFLICT);
    let other = history.step(&with(["one", "five"], "new"), &[&open]);
    let other = history.step(&with(["one", "six"], "new"), &[&other]);
    let merged = history.merge(&one, &other);
    assert_eq!(history.files(&merged), with(["two", "six"], "new"));
}

/// Of three Layers merged at once, two share what the ancestor of all does not have: who
/// took it back looks like who did not change anything.
#[test]
fn what_one_of_three_sides_took_back_from_another_is_not_lost() {
    let [gone, plain] = [(None, false), (Some("0"), false)];
    for [before, after] in [
        [WITHOUT, WITH],
        [WITH, WITHOUT],
        [plain, gone],
        [gone, plain],
    ] {
        for is_taken_back in [false, true] {
            let mut history = History::default();
            let start = history.start(&[("other", "0")]);
            let start = write(&mut history, &start, before);
            let change = write(&mut history, &start, after);
            let third = history.write(&start, "other", Some("1"));
            let [one, mut two] = ["one", "two"].map(|path| history.write(&change, path, Some("1")));
            if is_taken_back {
                two = write(&mut history, &two, before);
            }
            let merged = plan(&history.0, &[one], &[two, third]);
            install(&mut history.0, &merged);
            let files = history.files(merged.step().id());
            let expected = if is_taken_back { before.0 } else { after.0 };
            assert_eq!(files.get(FILE).map(String::as_str), expected, "{before:?}");
        }
    }
}
