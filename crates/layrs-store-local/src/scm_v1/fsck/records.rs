//! What the inspection keeps of the records: each has a number, given when it
//! is first read or named, and the numbers of those it names. That is about 100
//! bytes a record and 8 a reference, whatever the records hold.
use super::*;
use crate::scm_v1::cas::{
    FILE_KIND, Identity, OBSERVATION_KIND, OPERATION_KIND, digest_text, history_key, kind_of_code,
};

/// A record's number.
pub(super) type Number = u32;

/// What was read of a record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Copies {
    /// Nothing: it is only named.
    None,
    /// Damaged copies only.
    Damaged,
    /// A sound copy.
    Sound,
}

#[derive(Default)]
pub(super) struct Records {
    numbers: HashMap<Identity, Number>,
    known: Vec<(Identity, Copies)>,
    /// The ids of history records, whose digests do not give them.
    ids: HashMap<Number, String>,
    /// The Space of each View and history record, by its position in `spaces`.
    owners: HashMap<Number, usize>,
    spaces: Vec<String>,
    /// (a record, one it names).
    names: Vec<(Number, Number)>,
}

impl Records {
    pub(super) fn number(&mut self, identity: Identity) -> Number {
        *self.numbers.entry(identity).or_insert_with(|| {
            self.known.push((identity, Copies::None));
            (self.known.len() - 1) as Number
        })
    }

    /// The number of the history record of kind `code` named `id`.
    pub(super) fn history_number(&mut self, code: u8, id: &str) -> Number {
        let number = self.number((code, history_key(code, id)));
        self.ids.entry(number).or_insert_with(|| id.to_owned());
        number
    }

    /// Notes a sound copy, and returns whether it is the first.
    pub(super) fn mark_sound(&mut self, number: Number) -> bool {
        let copies = &mut self.known[number as usize].1;
        std::mem::replace(copies, Copies::Sound) != Copies::Sound
    }

    /// Notes a damaged copy, which a sound one makes up for.
    pub(super) fn mark_damaged(&mut self, number: Number) {
        let copies = &mut self.known[number as usize].1;
        if *copies == Copies::None {
            *copies = Copies::Damaged;
        }
    }

    pub(super) fn copies(&self, number: Number) -> Copies {
        self.known[number as usize].1
    }

    pub(super) fn is_sound(&self, number: Number) -> bool {
        self.copies(number) == Copies::Sound
    }

    pub(super) fn identity(&self, number: Number) -> Identity {
        self.known[number as usize].0
    }

    pub(super) fn code(&self, number: Number) -> u8 {
        self.identity(number).0
    }

    /// The record's id.
    pub(super) fn id(&self, number: Number) -> String {
        self.ids
            .get(&number)
            .cloned()
            .unwrap_or_else(|| digest_text(&self.identity(number).1))
    }

    /// The record's kind and id, for a message.
    pub(super) fn describe(&self, number: Number) -> String {
        let id = self.id(number);
        match self.code(number) {
            FILE_KIND => format!("File {id}"),
            OPERATION_KIND => format!("Operation {id}"),
            OBSERVATION_KIND => format!("StepObservation {id}"),
            code => match kind_of_code(code) {
                Some(kind) => format!("{kind:?} {id}"),
                None => format!("record {id} of kind {code}"),
            },
        }
    }

    pub(super) fn len(&self) -> usize {
        self.known.len()
    }

    pub(super) fn all(&self) -> std::ops::Range<Number> {
        0..self.known.len() as Number
    }

    /// The position of `space` in `spaces`, added when new.
    pub(super) fn space(&mut self, space: &str) -> usize {
        self.spaces
            .iter()
            .position(|known| known == space)
            .unwrap_or_else(|| {
                self.spaces.push(space.to_owned());
                self.spaces.len() - 1
            })
    }

    pub(super) fn spaces(&self) -> &[String] {
        &self.spaces
    }

    pub(super) fn set_owner(&mut self, number: Number, space: &str) {
        let space = self.space(space);
        self.owners.insert(number, space);
    }

    /// The Space a View or history record belongs to.
    pub(super) fn owner(&self, number: Number) -> Option<usize> {
        self.owners.get(&number).copied()
    }

    pub(super) fn add_name(&mut self, source: Number, target: Number) {
        self.names.push((source, target));
    }

    /// Ends the reading: `names` answers from now on.
    pub(super) fn seal(&mut self) {
        self.names.sort_unstable();
        self.names.dedup();
        self.names.shrink_to_fit();
    }

    /// The records `source` names, once sealed.
    pub(super) fn names(&self, source: Number) -> impl Iterator<Item = Number> + '_ {
        let start = self
            .names
            .partition_point(|(named_by, _)| *named_by < source);
        self.names[start..]
            .iter()
            .take_while(move |(named_by, _)| *named_by == source)
            .map(|(_, target)| *target)
    }

    /// Every (record, one it names), by record, once sealed.
    pub(super) fn all_names(&self) -> &[(Number, Number)] {
        &self.names
    }
}
