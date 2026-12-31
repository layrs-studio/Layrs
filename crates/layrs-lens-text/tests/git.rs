//! Merges drawn at random: each result has what both sides did and nothing else, and
//! is nearly always the one of `git merge-file`.
use layrs_lens_text::{Piece, marked, marker_end, merge};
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

fn shown<'t>(pieces: &[Piece], sides: [&'t [u8]; 2]) -> Vec<Shown<'t>> {
    let of_piece = |piece: &Piece| match piece {
        Piece::Merged { side, lines: at } => {
            let lines = lines(&sides[*side][at.clone()]).into_iter();
            lines.map(Shown::Line).collect()
        }
        Piece::Conflict(block) => {
            let lines = [0, 1].map(|side| lines(&sides[side][block.sides[side].clone()]));
            vec![Shown::Block(lines)]
        }
    };
    pieces.iter().flat_map(of_piece).collect()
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
            let result = shown(&pieces, sides);
            let texts = [&base[..], sides[0], sides[1]];
            assert!(Merge::of(texts, &result).is_right(), "case {case}");
            let blocks = pieces.iter().filter(|p| matches!(p, Piece::Conflict(_)));
            (
                blocks.count(),
                marked(&pieces, sides, names, marker_end(sides)),
            )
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
