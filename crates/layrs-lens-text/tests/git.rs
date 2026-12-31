//! Merges drawn at random: each result has what both sides did and nothing else, and
//! is nearly always the one of `git merge-file`.
use layrs_lens_text::{Piece, marked, merge};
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

/// Whether `result` is the base with the changes of both sides. That is: it has each
/// line that a side added, as many times and in the same order, but once what both
/// added alike at one place; it has no line that a side removed, and none from
/// elsewhere. The changes of a side are the fewest that make it out of the base, and
/// those of two sides do not touch.
fn has_both(texts: [&[u8]; 3], result: &[u8]) -> bool {
    let lines = |text| <[u8]>::split_inclusive(text, |byte| *byte == b'\n').collect::<Vec<_>>();
    let [base, ours, theirs] = texts.map(lines);
    let result = lines(result);
    // How many lines the rest of the base and of a side have in common, at most.
    let common = [&ours, &theirs].map(|side| {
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
    // Where each text is read to, and who changed what since the last line that
    // everyone has: nobody (0), a side (1 or 2), or both alike (3).
    let mut left = vec![([0; 4], 0)];
    let mut seen = HashSet::new();
    while let Some(state) = left.pop() {
        let ([b, o, t, r], changed) = state;
        if [b, o, t, r] == [base.len(), ours.len(), theirs.len(), result.len()] {
            return true;
        }
        if !seen.insert(state) {
            continue;
        }
        let mut read = |steps: [usize; 4], kept: [u32; 2], who: u8| {
            let to = [b + steps[0], o + steps[1], t + steps[2], r + steps[3]];
            let texts = [&base, &ours, &theirs, &result];
            let next = |text: usize| texts[text].get([b, o, t, r][text]);
            let mut read = (0..4).filter(|text| steps[*text] == 1).map(next);
            let line = read.next().expect("a text to read");
            let fewest = (0..2).all(|side| {
                let [from, to] = [[b, [o, t][side]], [to[0], to[side + 1]]];
                common[side][from[0]][from[1]]
                    == kept[side]
                        + common[side]
                            .get(to[0])
                            .and_then(|c| c.get(to[1]))
                            .copied()
                            .unwrap_or(0)
            });
            if line.is_some() && read.all(|other| other == line) && fewest {
                left.push((to, who));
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
        }
    }
    false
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
            let blocks = pieces.iter().filter(|p| matches!(p, Piece::Conflict(_)));
            (blocks.count(), marked(&pieces, sides, names))
        };
        let (blocks, result) = merged([&ours, &theirs], ["ours", "theirs"]);
        let turned = merged([&theirs, &ours], ["theirs", "ours"]);
        assert_eq!(turned.0, blocks, "case {case}: the other way round");
        if blocks == 0 {
            assert!(turned.1 == result, "case {case}: the other way round");
            let texts = [&base[..], &ours, &theirs];
            assert!(has_both(texts, &result), "case {case}");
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
