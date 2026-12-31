//! What a merge makes of a file that the sides changed.
use super::*;
use layrs_lens_text::{BASE_MARKER_END, Piece, is_text, marked, merge};
use std::borrow::Cow;

/// What the Conflicts of one merge may give to read, for who checks their blocks.
pub(super) const MAX_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;
/// How many lines the versions of one text may have: each takes memory of its own,
/// even an empty one.
const MAX_LINES: usize = 1 << 24;

/// The versions of a file that every side has.
pub(super) struct Versions<'e> {
    /// None when the sides have no version in common.
    base: Option<&'e FileId>,
    /// Whether the base is a file, that a Lens can read.
    is_real: bool,
    sides: Vec<&'e FileId>,
    /// The executable bit, once merged.
    pub(super) executable: bool,
}

/// What becomes of the content of a file.
pub(super) enum Content {
    Merged(FileId),
    /// A conflict in some of the pieces of its two sides.
    Blocks(Vec<Piece>),
    /// A conflict from its first byte to its last.
    Whole,
}

impl<'e> Versions<'e> {
    /// `None` when a side has something else than a file, or when they disagree
    /// on the executable bit.
    pub(super) fn of(bases: &[Option<&'e TreeEntry>], sides: &'e [TermEntry]) -> Option<Self> {
        let file = |entry: &'e TreeEntry| Some((entry.target().file_id()?, entry.executable()));
        let base = match bases {
            [] | [None] => None,
            [Some(base)] => Some(file(base)?),
            _ => return None,
        };
        let sides = sides.iter().map(|(_, entry)| file(entry.as_ref()?));
        let sides = sides.collect::<Option<Vec<_>>>()?;
        let bits = sides.iter().map(|side| side.1);
        let executable = merged_bit(bits, base.map(|base| base.1))?;
        Some(Self {
            base: base.map(|base| base.0),
            is_real: true,
            sides: sides.iter().map(|side| side.0).collect(),
            executable,
        })
    }

    /// These, whose base is a text with markers.
    pub(super) fn over_marked(self) -> Self {
        Self {
            is_real: false,
            ..self
        }
    }
}

impl Planner<'_> {
    /// Merges the versions of the file at `path`, with the call of the Lens that
    /// did it, if one is for it.
    pub(super) fn content(
        &mut self,
        path: &str,
        versions: &Versions,
        sides: &[TermEntry],
    ) -> MergeResult<(Content, Option<LensCall>)> {
        let base = versions.base;
        let mut changed: Vec<&FileId> = vec![];
        for &side in &versions.sides {
            if Some(side) != base && !changed.contains(&side) {
                changed.push(side);
            }
        }
        if changed.len() < 2 {
            let only = changed.first().copied().or(base);
            let only = only.expect("sides without a base changed the file");
            return Ok((Content::Merged(only.clone()), None));
        }
        let read = base.iter().chain(&changed).copied();
        if !self.files.has_room_for(read)? {
            return Ok((Content::Whole, None));
        }
        if let (Some(base), [(a, _), (b, _)]) = (base.filter(|_| versions.is_real), sides) {
            let answer = self.reconcile(path, [base, changed[0], changed[1]], [a, b])?;
            if let Some((content, lens)) = answer {
                return Ok((content, Some(lens)));
            }
        }
        Ok((self.merged_text(base, &changed, sides.len())?, None))
    }

    /// Merges texts by lines, one side after the other.
    fn merged_text(
        &mut self,
        base: Option<&FileId>,
        changed: &[&FileId],
        sides: usize,
    ) -> MergeResult<Content> {
        let (mut texts, mut lines) = (vec![], 0);
        let bases = base.iter().len();
        for (at, id) in base.iter().chain(changed).enumerate() {
            let text = self.files.get(id, "File content ID mismatch")?;
            lines += text.iter().filter(|byte| **byte == b'\n').count();
            // Nothing more is read for one that is not a text. Only what is a base, or
            // makes one, is a text with the markers of a base.
            let is_marked = (self.join || at < bases) && self.files.is_kept(id);
            if lines > MAX_LINES || !(is_text(&text) || is_marked) {
                return Ok(Content::Whole);
            }
            texts.push(text);
        }
        let texts: Vec<_> = texts.iter().map(|text| &text[..]).collect();
        let (base, texts) = texts.split_at(bases);
        let base = base.first().copied();
        let mut merged = Cow::Borrowed(texts[0]);
        for text in &texts[1..] {
            let both = [&merged[..], text];
            let pieces = merge(base.unwrap_or_default(), both);
            let conflicts = pieces
                .iter()
                .any(|piece| matches!(piece, Piece::Conflict(_)));
            // What is only a base keeps both sides of a conflict.
            if conflicts && !self.join {
                return Ok(match sides {
                    2 => Content::Blocks(pieces),
                    _ => Content::Whole,
                });
            }
            let names = ["one base", "another base"];
            merged = marked(&pieces, both, names, BASE_MARKER_END).into();
        }
        self.output_content(&merged)
    }

    /// Adds a merged content to the result, unless it has no room for it.
    pub(super) fn output_content(&mut self, bytes: &[u8]) -> MergeResult<Content> {
        let id = FileId::from_bytes(bytes);
        if self.join {
            if !self.files.keep(&id, bytes) {
                return Ok(Content::Whole);
            }
        } else if self.plan.files.contains_key(&id) || self.has_room(bytes.len()) {
            self.output_file(&id, bytes)?;
        } else {
            return Ok(Content::Whole);
        }
        Ok(Content::Merged(id))
    }

    /// Whether the result can have that many bytes of files more: they leave a
    /// quarter of it to the folders and to the conflicts.
    fn has_room(&self, bytes: usize) -> bool {
        let most = self.plan.limits.max_output_bytes / 4 * 3;
        self.output_bytes.saturating_add(bytes) <= most
    }

    /// Adds the Conflict of an entry that nothing merged, by the blocks of
    /// `content` when they can be shown.
    pub(super) fn file_conflict(
        &mut self,
        path: &str,
        [bases, sides]: [&[TermEntry]; 2],
        content: &Content,
        lens: Option<&LensCall>,
    ) -> MergeResult<ConflictId> {
        let pin = lens.map(|call| (&call.pin, call.implementation_digest.as_str()));
        let mut conflict = conflict(path, bases, sides, pin)?;
        if let Content::Blocks(pieces) = content {
            let placement = placement(path)?;
            let version = |kind, (step, entry): &TermEntry| -> MergeResult<_> {
                let term = term(kind, step, entry, &placement)?;
                let file = entry.as_ref().and_then(|entry| entry.target().file_id());
                let file = file.ok_or_else(|| invalid("a version in blocks is a file"))?;
                Ok(semantic_blocks::Version {
                    term: term["termId"].as_str().expect("a term ID").to_owned(),
                    text: self.files.get(file, "File content ID mismatch")?,
                })
            };
            let base = match bases {
                [base @ (_, Some(_))] => Some(version("base", base)?),
                _ => None,
            };
            let sides = [version("side", &sides[0])?, version("side", &sides[1])?];
            let texts = base.iter().chain(&sides).map(|version| version.text.len());
            let mut payload = self.payload_bytes + texts.sum::<usize>();
            let most = self.plan.file_policy.limits.max_blocks;
            let blocks = if payload <= MAX_PAYLOAD_BYTES {
                semantic_blocks::in_blocks(&conflict, pieces, base, sides, most)?
            } else {
                None
            };
            if let Some((in_blocks, fragments)) = blocks {
                let written = fragments.values().map(Vec::len).sum::<usize>();
                payload += written;
                let output = written + in_blocks.canonical_bytes()?.len();
                if payload <= MAX_PAYLOAD_BYTES && self.has_room(output) {
                    self.payload_bytes = payload;
                    conflict = in_blocks;
                    for (id, bytes) in fragments {
                        self.output_file(&id, &bytes)?;
                    }
                }
            }
        }
        let id = conflict.id();
        self.charge(conflict.canonical_bytes()?.len())?;
        self.plan.conflicts.insert(id.clone(), conflict);
        Ok(id)
    }
}
