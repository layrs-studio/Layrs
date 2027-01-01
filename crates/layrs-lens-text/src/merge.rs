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

/// The lines of the text `base` that `side` does not have, none where it only adds some.
/// With those before that are the same: which ones were added or removed is not sure.
pub fn changed_lines(base: &[u8], side: &[u8]) -> Vec<Range<usize>> {
    let mut numbers = HashMap::new();
    let [base, side] = [base, side].map(|text| Text::new(text, &mut numbers).lines);
    let changes = Differ::new(numbers.len()).changes(&base, &side);
    let mut from = 0;
    let place = |Change { before, after }| {
        let changed = match (before.is_empty(), after.is_empty()) {
            (true, _) => &side[after],
            (_, true) => &base[before.clone()],
            _ => &[],
        };
        let kept = base[from..before.start].iter().rev();
        let moved = changed.iter().rev().cycle();
        let same = kept.zip(moved).take_while(|(a, b)| a == b).count();
        from = before.end;
        before.start - same..before.end
    };
    changes.into_iter().map(place).collect()
}

/// Whether some of these changes of one text have the same lines as others, or touch them.
pub fn changes_touch(ours: &[Range<usize>], theirs: &[Range<usize>]) -> bool {
    ours.iter().any(|one| {
        let next = theirs.partition_point(|other| other.end < one.start);
        theirs.get(next).is_some_and(|other| other.start <= one.end)
    })
}

/// Adds both `versions` of a block to `text`, between markers that have their `names`
/// and this `end`.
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

/// How the markers end: as the first line of both sides.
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
