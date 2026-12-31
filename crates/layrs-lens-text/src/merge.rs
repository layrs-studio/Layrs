//! What two sides did to a text, brought together.
use crate::diff::{Change, Differ};
use std::collections::HashMap;
use std::ops::Range;

/// A piece of the result, in order. Ranges are in bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Piece {
    /// Taken from this one of the sides.
    Merged {
        side: usize,
        lines: Range<usize>,
    },
    Conflict(Block),
}

/// Lines that both sides changed, each in its own way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    /// What they replace. None when they do not alone: another block does too, or
    /// lines that both sides have.
    pub base: Option<Range<usize>>,
    pub sides: [Range<usize>; 2],
}

/// Whether `bytes` can be merged by lines.
pub fn is_text(bytes: &[u8]) -> bool {
    !bytes.contains(&0)
}

/// Merges two sides of the text `base` by lines: lines that both changed, or that
/// touch, are a conflict.
pub fn merge(base: &[u8], sides: [&[u8]; 2]) -> Vec<Piece> {
    // The same one, whichever way round the sides are.
    let first = usize::from(sides[0] > sides[1]);
    let mut numbers = HashMap::new();
    let base = Text::new(base, &mut numbers);
    let sides = sides.map(|side| Text::new(side, &mut numbers));
    let mut differ = Differ::new(numbers.len());
    let changes = [0, 1].map(|side| differ.changes(&base.lines, &sides[side].lines));
    let mut parts: Vec<Part> = vec![];
    for part in together(&changes, &sides) {
        if part.taken.is_some() {
            parts.push(part);
            continue;
        }
        for part in part.narrowed(&sides, &mut differ, first) {
            match parts.last_mut().filter(|last| last.is_close_to(&part)) {
                Some(last) => last.join(part),
                None => parts.push(part),
            }
        }
    }
    pieces(parts, &base, &sides)
}

/// The text of `pieces`, with both `sides` of each conflict between markers that
/// have their `names` and this `end`.
pub fn marked(pieces: &[Piece], sides: [&[u8]; 2], names: [&str; 2], end: &str) -> Vec<u8> {
    let mut text = vec![];
    for piece in pieces {
        match piece {
            Piece::Merged { side, lines } => text.extend_from_slice(&sides[*side][lines.clone()]),
            Piece::Conflict(block) => {
                let versions = [0, 1].map(|side| &sides[side][block.sides[side].clone()]);
                mark(&mut text, versions, names, end);
            }
        }
    }
    text
}

/// Adds both `versions` of a block to `text`, between markers that end by `end`.
pub fn mark(text: &mut Vec<u8>, versions: [&[u8]; 2], names: [&str; 2], end: &str) {
    let markers = [
        format!("<<<<<<< {}{end}", names[0]),
        format!("======={end}"),
    ];
    for (marker, version) in markers.iter().zip(versions) {
        text.extend_from_slice(marker.as_bytes());
        text.extend_from_slice(version);
        if !text.ends_with(b"\n") {
            text.extend_from_slice(end.as_bytes());
        }
    }
    text.extend_from_slice(format!(">>>>>>> {}{end}", names[1]).as_bytes());
}

/// How a marker ends in what is only a base: a text has no NUL, so that none of its
/// lines is taken for one that the base has.
pub const BASE_MARKER_END: &str = "\0\n";

/// How the other markers end: as the first line of both sides.
pub fn marker_end(sides: [&[u8]; 2]) -> &'static str {
    let is_crlf = |side: &[u8]| {
        let mut lines = side.split_inclusive(|byte| *byte == b'\n');
        lines.next().is_some_and(|line| line.ends_with(b"\r\n"))
    };
    if sides.into_iter().all(is_crlf) {
        "\r\n"
    } else {
        "\n"
    }
}

struct Text {
    /// Where each line starts, then the end. A line has its line feed: a last
    /// one without it is not the same as one with it.
    starts: Vec<usize>,
    /// A number for each line, the same one for equal lines.
    lines: Vec<u32>,
}

impl Text {
    fn new<'a>(bytes: &'a [u8], numbers: &mut HashMap<&'a [u8], u32>) -> Self {
        let (mut starts, mut lines) = (vec![0], vec![]);
        for line in bytes.split_inclusive(|byte| *byte == b'\n') {
            let next = numbers.len() as u32;
            lines.push(*numbers.entry(line).or_insert(next));
            starts.push(starts[starts.len() - 1] + line.len());
        }
        Self { starts, lines }
    }
    fn range(&self, lines: Range<usize>) -> Range<usize> {
        self.starts[lines.start]..self.starts[lines.end]
    }
}

/// Lines that a side changed, or both, by their numbers.
struct Part {
    /// The side that the result takes them from; none where they conflict.
    taken: Option<usize>,
    /// Where what they replace starts and ends, unless other lines of the sides
    /// have this start or this end.
    base: [Option<usize>; 2],
    sides: [Range<usize>; 2],
}

/// Puts the changes of the sides together where they overlap or touch.
fn together(changes: &[Vec<Change>; 2], sides: &[Text; 2]) -> Vec<Part> {
    let mut left = changes.each_ref().map(|changes| changes.iter().peekable());
    // From an unchanged line of the base to the same one in each side.
    let mut shift = [0isize; 2];
    let mut parts = vec![];
    loop {
        let next = left.each_mut().map(|left| left.peek().copied());
        let starts = next.iter().flatten().map(|change| change.before.start);
        let Some(start) = starts.min() else {
            return parts;
        };
        let shifted = |line: usize, shift: isize| (line as isize + shift) as usize;
        let from = shift.map(|shift| shifted(start, shift));
        let mut end = start;
        let mut changed = [false; 2];
        while let Some(side) = [0, 1].into_iter().find(|side| {
            let change = left[*side].peek();
            change.is_some_and(|change| change.before.start <= end)
        }) {
            let change = left[side].next().expect("a change");
            end = end.max(change.before.end);
            shift[side] = change.after.end as isize - change.before.end as isize;
            changed[side] = true;
        }
        // The same change, made by both, is not one to settle.
        if let [Some(ours), Some(theirs)] = next {
            let lines = |side: usize, change: &Change| &sides[side].lines[change.after.clone()];
            if ours.before == theirs.before && lines(0, ours) == lines(1, theirs) {
                continue;
            }
        }
        parts.push(Part {
            taken: match changed {
                [true, true] => None,
                [ours, _] => Some(usize::from(!ours)),
            },
            base: [Some(start), Some(end)],
            sides: [0, 1].map(|side| from[side]..shifted(end, shift[side])),
        });
    }
}

impl Part {
    /// Leaves out of a conflict the lines that both sides have. They are compared
    /// from the side `first`.
    fn narrowed(self, sides: &[Text; 2], differ: &mut Differ, first: usize) -> Vec<Self> {
        if self.sides.iter().any(Range::is_empty) {
            return vec![self];
        }
        let lines = |side: usize| &sides[side].lines[self.sides[side].clone()];
        let changes = differ.changes(lines(first), lines(1 - first));
        if changes.is_empty() {
            let taken = Some(0);
            return vec![Self { taken, ..self }];
        }
        let whole = lines(first).len();
        let part = |change: Change| {
            let starts = change.before.start == 0;
            let ends = change.before.end == whole;
            let lines = [change.before, change.after];
            Self {
                taken: None,
                base: [
                    self.base[0].filter(|_| starts),
                    self.base[1].filter(|_| ends),
                ],
                sides: [0, 1].map(|side| {
                    let (from, lines) = (self.sides[side].start, &lines[side ^ first]);
                    from + lines.start..from + lines.end
                }),
            }
        };
        changes.into_iter().map(part).collect()
    }

    /// Whether too little is between two conflicts to show them apart.
    fn is_close_to(&self, next: &Self) -> bool {
        let between = next.sides[0].start - self.sides[0].end;
        self.taken.is_none() && next.taken.is_none() && between <= 3
    }

    fn join(&mut self, next: Self) {
        self.base[1] = next.base[1];
        for (lines, next) in self.sides.iter_mut().zip(next.sides) {
            lines.end = next.end;
        }
    }
}

fn pieces(parts: Vec<Part>, base: &Text, sides: &[Text; 2]) -> Vec<Piece> {
    let mut pieces = vec![];
    let lines = |side: usize, lines: Range<usize>| {
        let lines = sides[side].range(lines);
        (!lines.is_empty()).then_some(Piece::Merged { side, lines })
    };
    // The first line of `ours` that is not in a piece.
    let mut at = 0;
    for part in parts {
        let [ours, theirs] = part.sides;
        if part.taken == Some(0) {
            continue;
        }
        pieces.extend(lines(0, at..ours.start));
        at = ours.end;
        if part.taken.is_some() {
            pieces.extend(lines(1, theirs));
            continue;
        }
        let replaced = part.base[0].zip(part.base[1]);
        pieces.push(Piece::Conflict(Block {
            base: replaced.map(|(start, end)| base.range(start..end)),
            sides: [sides[0].range(ours), sides[1].range(theirs)],
        }));
    }
    pieces.extend(lines(0, at..sides[0].lines.len()));
    pieces
}

#[cfg(test)]
mod tests {
    use super::*;

    fn merged(base: &str, ours: &str, theirs: &str) -> String {
        let (base, sides) = (base.as_bytes(), [ours.as_bytes(), theirs.as_bytes()]);
        let text = marked(&merge(base, sides), sides, ["ours", "theirs"], "\n");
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
}
