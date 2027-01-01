//! The lines that differ between two files.
//!
//! The `similar` library finds the fewest, with the algorithm of Myers. What is
//! around it keeps that search short, by the texts alone and never by a clock: every
//! machine has to merge alike.
use similar::algorithms::{DiffHook, myers};
use std::convert::Infallible;
use std::ops::Range;

/// With more lines than that to remove and to add, of those that both files have, the
/// search would take long: from the first line that differs to the last one, all is
/// one change.
const MOST_CHANGES: usize = 10_000;

/// Lines of the first file, and what the second one has instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Change {
    pub before: Range<usize>,
    pub after: Range<usize>,
}

/// Compares files whose lines are numbers: equal ones for equal lines.
pub(crate) struct Differ {
    /// Whether each of the two files has a line.
    has: [Vec<bool>; 2],
}

impl Differ {
    /// For lines below `numbers`.
    pub fn new(numbers: usize) -> Self {
        Self {
            has: [vec![false; numbers], vec![false; numbers]],
        }
    }

    pub fn changes(&mut self, before: &[u32], after: &[u32]) -> Vec<Change> {
        let same = |(a, b): &(&u32, &u32)| a == b;
        let head = before.iter().zip(after).take_while(same).count();
        let ends = before[head..].iter().rev().zip(after[head..].iter().rev());
        let tail = ends.take_while(same).count();
        let files = [before, after].map(|lines| &lines[head..lines.len() - tail]);
        // A line that the other file does not have is a change: only the others
        // are to search.
        self.note(files, true);
        let shared = [0, 1].map(|file| {
            let has = &self.has[1 - file];
            let lines = files[file].iter().enumerate();
            lines.filter(|(_, line)| has[**line as usize]).unzip()
        });
        self.note(files, false);
        let [(a, a_lines), (b, b_lines)]: [(Vec<usize>, Vec<u32>); 2] = shared;
        let mut kept = Kept(vec![]);
        if differ_by(&a_lines, &b_lines, MOST_CHANGES) {
            let (a, b) = (0..a.len(), 0..b.len());
            let Ok(()) = myers::diff(&mut kept, &a_lines[..], a, &b_lines[..], b);
        }
        let mut changes = vec![];
        let mut from = [head; 2];
        let kept = kept.0.into_iter().flat_map(|[from, other, count]| {
            let pairs = a[from..].iter().zip(&b[other..]).take(count);
            pairs.map(|(line, other)| [*line, *other])
        });
        for lines in kept.chain([files.map(<[u32]>::len)]) {
            let to = lines.map(|line| head + line);
            if from != to {
                changes.push(Change {
                    before: from[0]..to[0],
                    after: from[1]..to[1],
                });
            }
            from = to.map(|line| line + 1);
        }
        lowered(changes, before, after)
    }

    fn note(&mut self, files: [&[u32]; 2], is_there: bool) {
        for (has, lines) in self.has.iter_mut().zip(files) {
            lines.iter().for_each(|line| has[*line as usize] = is_there);
        }
    }
}

/// The lines that stay: where they start in each file, and how many follow.
struct Kept(Vec<[usize; 3]>);

impl DiffHook for Kept {
    type Error = Infallible;

    fn equal(&mut self, before: usize, after: usize, count: usize) -> Result<(), Infallible> {
        self.0.push([before, after, count]);
        Ok(())
    }
}

/// Whether `most` lines or fewer are removed or added from `a` to `b`: the search of
/// Myers in one direction, which only counts them.
fn differ_by(a: &[u32], b: &[u32], most: usize) -> bool {
    let most = most.min(a.len() + b.len());
    // How far in `a` each diagonal goes: here, as many lines of both files are read.
    let middle = most + 1;
    let mut reached = vec![0; 2 * middle + 1];
    for changes in 0..=most {
        let [first, last] = [middle - changes, middle + changes];
        for diagonal in (first..=last).step_by(2) {
            let [added, removed] = [reached[diagonal + 1], reached[diagonal - 1] + 1];
            let is_added = diagonal == first || (diagonal != last && removed <= added);
            let mut x = if is_added { added } else { removed };
            let mut y = x + middle - diagonal;
            while x < a.len() && y < b.len() && a[x] == b[y] {
                (x, y) = (x + 1, y + 1);
            }
            if x >= a.len() && y >= b.len() {
                return true;
            }
            reached[diagonal] = x;
        }
    }
    false
}

/// Puts lines that are only added, or only removed, as low as they can be: a change
/// that could be at several places is then at the same one for both sides of a merge.
fn lowered(changes: Vec<Change>, before: &[u32], after: &[u32]) -> Vec<Change> {
    let mut lowered: Vec<Change> = vec![];
    for Change {
        before: mut a,
        after: mut b,
    } in changes.into_iter().rev()
    {
        loop {
            if let Some(next) = lowered.last().filter(|next| next.before.start == a.end) {
                (a.end, b.end) = (next.before.end, next.after.end);
                lowered.pop();
            }
            let (lines, moved) = match (a.is_empty(), b.is_empty()) {
                (true, _) => (after, &b),
                (_, true) => (before, &a),
                _ => break,
            };
            let is_last = a.end == before.len() || b.end == after.len();
            if is_last || lines[moved.start] != lines[moved.end] {
                break;
            }
            a = a.start + 1..a.end + 1;
            b = b.start + 1..b.end + 1;
        }
        lowered.push(Change {
            before: a,
            after: b,
        });
    }
    lowered.reverse();
    lowered
}

#[cfg(test)]
mod tests {
    use super::*;

    fn changes(before: &[u32], after: &[u32]) -> Vec<[Range<usize>; 2]> {
        let changes = Differ::new(1 << 15).changes(before, after);
        let ranges = changes
            .into_iter()
            .map(|change| [change.before, change.after]);
        ranges.collect()
    }

    #[test]
    fn a_change_is_at_the_lowest_place_it_can_be() {
        assert_eq!(changes(&[1, 2, 2, 3], &[1, 2, 2, 2, 3]), [[3..3, 3..4]]);
        assert_eq!(changes(&[1, 2, 2, 2, 3], &[1, 2, 2, 3]), [[3..4, 3..3]]);
        // It meets the next one there.
        assert_eq!(changes(&[1, 1, 2], &[1, 1, 1, 3]), [[2..3, 2..4]]);
    }

    #[test]
    fn past_the_limit_what_differs_is_one_change() {
        assert!(differ_by(&[1, 2, 3], &[2, 3, 1], 2));
        assert!(!differ_by(&[1, 2, 3], &[2, 3, 1], 1));
        let lines = |middle: Vec<u32>| [vec![0], middle, vec![1 << 14]].concat();
        let turned = lines((1..=6_000).rev().collect());
        assert_eq!(
            changes(&lines((1..=6_000).collect()), &turned),
            [[1..6_001, 1..6_001]]
        );
    }
}
