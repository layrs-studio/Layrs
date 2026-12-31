//! Merges drawn at random: each result has what both sides did and nothing else, and
//! is nearly always the one of `git merge-file`.
use layrs_lens_text::{Piece, as_base, mark, marker_end, merge};
use std::collections::HashSet;
use std::path::Path;
use std::process::Command;

struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 32) as usize % limit
    }
    /// Few `words` make many equal lines.
    fn lines(&mut self, count: usize, words: usize) -> Vec<String> {
        let line = |_| match self.below(12) {
            0 => String::new(),
            1 => "}".into(),
            _ => format!("word {}", self.below(words)),
        };
        (0..count).map(line).collect()
    }
    /// `edits` times, up to `run` lines are added, removed, copied or replaced.
    fn edited(&mut self, lines: &[String], edits: usize, run: usize, words: usize) -> Vec<String> {
        let mut lines = lines.to_vec();
        for _ in 0..edits {
            let count = 1 + self.below(run);
            let start = self.below(lines.len() + 1);
            let end = (start + count).min(lines.len());
            match self.below(5) {
                0 => drop(lines.splice(start..start, self.lines(count, words))),
                1 => drop(lines.drain(start..end)),
                2 => {
                    let copy = lines[start..end].to_vec();
                    let to = self.below(lines.len() + 1);
                    drop(lines.splice(to..to, copy));
                }
                _ => drop(lines.splice(start..end, self.lines(count, words))),
            }
        }
        lines
    }
    fn text(&mut self, lines: &[String], ends: usize) -> Vec<u8> {
        let mut text = String::new();
        for line in lines {
            let crlf = ends == 1 || (ends == 2 && self.below(2) == 0);
            text.extend([line.as_str(), if crlf { "\r\n" } else { "\n" }]);
        }
        if self.below(4) == 0 && text.ends_with('\n') {
            text.pop();
        }
        text.into_bytes()
    }
}

type Line<'t> = &'t [u8];

fn lines(text: &[u8]) -> Vec<Line> {
    text.split_inclusive(|byte| *byte == b'\n').collect()
}

/// What a result has at one place.
enum Shown<'t> {
    Line(Line<'t>),
    /// The lines of each side in a conflict.
    Block([Vec<Line<'t>>; 2]),
}

/// The merged text, with both versions of a conflict between markers.
fn marked(pieces: &[Piece], sides: [&[u8]; 2], names: [&str; 2]) -> Vec<u8> {
    let mut text = vec![];
    for piece in pieces {
        match piece {
            Piece::Merged { side, lines } => text.extend_from_slice(&sides[*side][lines.clone()]),
            Piece::Conflict(block) => {
                let versions = [0, 1].map(|side| &sides[side][block.sides[side].clone()]);
                mark(&mut text, versions, names, marker_end(sides));
            }
        }
    }
    text
}

/// Reads a marked text back: no line drawn is like a marker.
fn shown<'t>(text: &'t [u8], sides: [&[u8]; 2]) -> Vec<Shown<'t>> {
    let mut lines = lines(text).into_iter().peekable();
    let mut shown = vec![];
    while let Some(line) = lines.next() {
        if !line.starts_with(b"<<<<<<< ") {
            shown.push(Shown::Line(line));
            continue;
        }
        let mut version = |marker: &[u8]| {
            let lines = lines.by_ref();
            let version = lines.take_while(|line| !line.starts_with(marker));
            version.collect::<Vec<_>>()
        };
        let mut versions = [version(b"======="), version(b">>>>>>> ")];
        // A side that ends without a line end has one before the marker.
        let is_last = lines.peek().is_none();
        for (version, side) in versions.iter_mut().zip(sides) {
            if let Some(last) = version.last_mut() {
                if is_last && !side.ends_with(b"\n") {
                    *last = last.strip_suffix(marker_end(sides).as_bytes()).unwrap();
                }
            }
        }
        shown.push(Shown::Block(versions));
    }
    shown
}

/// Where the base, both sides and the result are read to.
type Place = [usize; 4];

/// A merge to explain.
struct Merge<'t> {
    /// The base, then the sides.
    texts: [Vec<Line<'t>>; 3],
    result: &'t [Shown<'t>],
    /// How many lines the rest of the base and of a side have in common, at most.
    common: [Vec<Vec<u32>>; 2],
}

impl<'t> Merge<'t> {
    fn of(texts: [&'t [u8]; 3], result: &'t [Shown<'t>]) -> Self {
        let texts = texts.map(lines);
        let [base, sides @ ..] = &texts;
        let common = sides.each_ref().map(|side| {
            let mut common = vec![vec![0u32; side.len() + 1]; base.len() + 1];
            for (b, line) in base.iter().enumerate().rev() {
                for (s, other) in side.iter().enumerate().rev() {
                    common[b][s] = match line == other {
                        true => common[b + 1][s + 1] + 1,
                        false => common[b + 1][s].max(common[b][s + 1]),
                    };
                }
            }
            common
        });
        Self {
            texts,
            result,
            common,
        }
    }

    /// Whether the result is the base with the changes of both sides. That is: it has
    /// each line that a side added, as many times and in the same order, but once what
    /// both added alike at one place; it has no line that a side removed, and none from
    /// elsewhere. The changes of a side are the fewest that make it out of the base, and
    /// those of two sides do not touch, but in a block, which has all the lines of both.
    fn is_right(&self) -> bool {
        let end = [0, 1, 2].map(|text| self.texts[text].len());
        let end = [end[0], end[1], end[2], self.result.len()];
        // Who changed what since the last line that everyone has: nobody (0), a side
        // (1 or 2), or both, alike or in a block (3).
        let mut left = vec![([0; 4], 0)];
        // Where a block may start: tried once nothing else explains the lines.
        let mut starts = vec![];
        let mut seen = HashSet::new();
        loop {
            let Some((from, changed)) = left.pop() else {
                let Some(start) = starts.pop() else {
                    return false;
                };
                left.extend(self.ends_of_block(start).map(|end| (end, 3)));
                continue;
            };
            if from == end {
                return true;
            }
            if !seen.insert((from, changed)) {
                continue;
            }
            // Reads one line, the same one in each text that has a step to take.
            let mut read = |steps: [usize; 4], kept: [u32; 2], who: u8| {
                let result = match self.result.get(from[3]) {
                    Some(Shown::Line(line)) => Some(line),
                    _ => None,
                };
                let next = |text: usize| match text {
                    3 => result,
                    _ => self.texts[text].get(from[text]),
                };
                let mut read = (0..4).filter(|text| steps[*text] == 1).map(next);
                let line = read.next().expect("a text to read");
                if line.is_some() && read.all(|other| other == line) {
                    let to = [0, 1, 2, 3].map(|text| from[text] + steps[text]);
                    left.extend(self.are_fewest(from, to, kept).then_some((to, who)));
                }
            };
            read([1, 1, 1, 1], [1, 1], 0);
            if changed == 0 || changed == 1 {
                read([1, 0, 1, 0], [0, 1], 1);
                read([0, 1, 0, 1], [0, 0], 1);
            }
            if changed == 0 || changed == 2 {
                read([1, 1, 0, 0], [1, 0], 2);
                read([0, 0, 1, 1], [0, 0], 2);
            }
            if changed == 0 || changed == 3 {
                read([1, 0, 0, 0], [0, 0], 3);
                read([0, 1, 1, 1], [0, 0], 3);
                starts.push(from);
            }
        }
    }

    /// Whether the changes of the sides stay the fewest, with so many lines of the
    /// base `kept` between two places.
    fn are_fewest(&self, from: Place, to: Place, kept: [u32; 2]) -> bool {
        (0..2).all(|side| {
            let common = |at: Place| self.common[side][at[0]][at[side + 1]];
            common(from) == kept[side] + common(to)
        })
    }

    /// Where a block may end that starts at `from`, with the lines around it that both
    /// sides have; the nearest is the last.
    fn ends_of_block(&self, from: Place) -> impl Iterator<Item = Place> {
        let (mut to, mut read) = (from, vec![]);
        for shown in &self.result[from[3]..] {
            let next = match shown {
                Shown::Line(line) => [std::slice::from_ref(line); 2],
                Shown::Block(block) => [&block[0][..], &block[1]],
            };
            let is_there = |side: usize| self.texts[side][to[side]..].starts_with(next[side - 1]);
            if !(is_there(1) && is_there(2)) {
                break;
            }
            to = [
                to[0],
                to[1] + next[0].len(),
                to[2] + next[1].len(),
                to[3] + 1,
            ];
            if !read.is_empty() || matches!(shown, Shown::Block(_)) {
                read.push(to);
            }
        }
        let mut ends = vec![];
        // What the lines of the base up to there have in common with the first ones of
        // each side.
        let mut kept = [1, 2].map(|side| vec![0; to[side] - from[side] + 1]);
        for base in from[0]..=self.texts[0].len() {
            for to in &read {
                let to = [base, to[1], to[2], to[3]];
                let kept = [0, 1].map(|side| kept[side][to[side + 1] - from[side + 1]]);
                ends.extend(self.are_fewest(from, to, kept).then_some(to));
            }
            let Some(line) = self.texts[0].get(base).filter(|_| !read.is_empty()) else {
                break;
            };
            for (side, kept) in kept.iter_mut().enumerate() {
                let mut before = 0;
                for at in 1..kept.len() {
                    let is_same = self.texts[side + 1][from[side + 1] + at - 1] == *line;
                    let longer = if is_same { before + 1 } else { kept[at - 1] };
                    before = kept[at];
                    kept[at] = before.max(longer);
                }
            }
        }
        ends.sort_by_key(|end| std::cmp::Reverse(end[3]));
        ends.into_iter()
    }
}

/// How merges compare to those of `git`.
#[derive(Debug, Default)]
struct Count {
    /// Merged without a conflict.
    clean: usize,
    same: usize,
    /// Merged by both, into another text.
    other: usize,
}

/// Merges `cases` texts of up to `most` lines.
fn compare(name: &str, cases: usize, most: usize, edits: usize, runs: [usize; 3]) -> Count {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    std::fs::create_dir_all(&folder).unwrap();
    let mut count = Count::default();
    for case in 1..=cases {
        let random = &mut Random((case as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let lines = random.below(most + 1);
        let words = [3, 8, 40, 1_000_000][random.below(4)];
        let base = random.lines(lines, words);
        let mut edited = |lines: &[String]| {
            let (edits, run) = (1 + random.below(edits), runs[random.below(3)]);
            random.edited(lines, edits, run, words)
        };
        let ours = edited(&base);
        // Now and then both sides have changes in common.
        let theirs = edited(if case % 3 == 0 { &ours } else { &base });
        let ends = [0, 0, 1, 2][case % 4];
        let [base, ours, theirs] = [base, ours, theirs].map(|lines| random.text(&lines, ends));
        for (name, text) in [("base", &base), ("ours", &ours), ("theirs", &theirs)] {
            std::fs::write(folder.join(name), text).unwrap();
        }
        let merged = |sides: [&[u8]; 2], names| {
            let pieces = merge(&base, sides);
            let text = marked(&pieces, sides, names);
            let result = shown(&text, sides);
            let texts = [&base[..], sides[0], sides[1]];
            assert!(Merge::of(texts, &result).is_right(), "case {case}");
            let blocks = pieces.iter().filter(|p| matches!(p, Piece::Conflict(_)));
            (blocks.count(), text)
        };
        let (blocks, result) = merged([&ours, &theirs], ["ours", "theirs"]);
        let turned = merged([&theirs, &ours], ["theirs", "ours"]);
        assert_eq!(turned.0, blocks, "case {case}: the other way round");
        if blocks == 0 {
            assert!(turned.1 == result, "case {case}: the other way round");
            count.clean += 1;
        }
        for side in [&ours, &theirs] {
            assert!(
                merged([side, &base], [""; 2]) == (0, side.clone()),
                "case {case}"
            );
        }
        let git = Command::new("git")
            .current_dir(&folder)
            .args(["-c", "merge.conflictStyle=merge", "merge-file", "-p"])
            .args(["ours", "base", "theirs"])
            .output()
            .unwrap();
        let is_same = result == git.stdout;
        count.same += usize::from(is_same);
        count.other += usize::from(!is_same && blocks == 0 && git.status.success());
    }
    println!("{name}: {count:?} of {cases}");
    count
}

#[test]
fn small_texts_have_what_both_sides_did() {
    let count = compare("small", 1_500, 12, 2, [1, 2, 3]);
    assert!(
        count.clean > 300 && count.same > 1_300 && count.other < 5,
        "{count:?}"
    );
}

#[test]
fn texts_have_what_both_sides_did() {
    let count = compare("middle", 500, 200, 6, [1, 3, 20]);
    assert!(
        count.clean > 50 && count.same > 300 && count.other < 5,
        "{count:?}"
    );
}

fn merged(base: &str, ours: &str, theirs: &str) -> String {
    let (base, sides) = (base.as_bytes(), [ours.as_bytes(), theirs.as_bytes()]);
    let text = marked(&merge(base, sides), sides, ["ours", "theirs"]);
    String::from_utf8(text).unwrap()
}

#[test]
fn a_line_that_both_sides_add_is_there_once() {
    assert_eq!(
        merged("a\nz\n", "a\nnew\nz\n", "a\nnew\nz\n"),
        "a\nnew\nz\n"
    );
    let ours = "one\nb\nc\nd\nnew\nz\n";
    assert_eq!(
        merged("a\nb\nc\nd\nz\n", ours, "a\nb\nc\nd\nnew\nz\n"),
        ours
    );
}

#[test]
fn two_different_additions_at_one_place_conflict() {
    assert_eq!(
        merged("a\nz\n", "a\nours\nz\n", "a\ntheirs\nz\n"),
        "a\n<<<<<<< ours\nours\n=======\ntheirs\n>>>>>>> theirs\nz\n"
    );
}

#[test]
fn a_line_added_after_a_last_one_that_lost_its_end_conflicts() {
    assert_eq!(
        merged("a\n", "a", "a\nb\n"),
        "<<<<<<< ours\na\n=======\na\nb\n>>>>>>> theirs\n"
    );
}

#[test]
fn a_block_has_the_base_that_it_replaces_alone() {
    let bases = |base: &str, ours: &str, theirs: &str| {
        let pieces = merge(base.as_bytes(), [ours.as_bytes(), theirs.as_bytes()]);
        let blocks = pieces.into_iter().filter_map(|piece| match piece {
            Piece::Conflict(block) => Some(block.base.map(|lines| base[lines].to_owned())),
            Piece::Merged { .. } => None,
        });
        blocks.collect::<Vec<_>>()
    };
    assert_eq!(
        bases("a\nb\nc\n", "a\nx\nc\n", "a\ny\nc\n"),
        [Some("b\n".into())]
    );
    // Both rewrote the line in five, four of them the same.
    let common = "one\ntwo\nthree\nfour\n";
    let rewritten = |n: u8| format!("first {n}\n{common}last {n}\n");
    assert_eq!(bases("old\n", &rewritten(1), &rewritten(2)), [None, None]);
    assert_eq!(bases("", "ours\n", "theirs\n"), [Some(String::new())]);
    // Both rewrote the first line alike: with it back, it would be there twice.
    assert_eq!(bases("a\nb\n", "A\nb\n", "A\nB\n"), [None]);
    assert_eq!(bases("a\nb\n", "a\nB\n", "A\nB\n"), [None]);
}

/// Whoever changed a base where it has a conflict is not alone: the line that both
/// kept, each where another version had it, is not lost.
#[test]
fn a_base_has_one_line_for_a_conflict() {
    let sides: [&[u8]; 2] = [b"a\nkept\none\nz\n", b"a\nother\nkept\nz\n"];
    let base = as_base(&merge(b"a\nz\n", sides), sides);
    assert_eq!(base, b"a\n\0\nz\n");
    let settled: [&[u8]; 2] = [b"a\none\nother\nkept\nz\n", b"a\nkept\none\nother\nz\n"];
    let text = marked(&merge(&base, settled), settled, ["ours", "theirs"]);
    assert!(text.windows(5).any(|line| line == b"kept\n"));
}
