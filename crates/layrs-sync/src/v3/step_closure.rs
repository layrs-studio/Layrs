//! What some Steps and their history name, without what other Steps already
//! include, in one answer: records of canonical objects, compressed as one
//! stream.
use super::{ObjectKind, SyncV3Protocol, V3Result, V3ValidationError, ValidateV3};
use layrs_core::scm::{SpaceId, StepId};
use serde::{Deserialize, Serialize};
use std::io::{self, BufRead, Read, Write};

/// Steps a request may name, wanted or held.
pub const MAX_CLOSURE_STEP_IDS: usize = 4_096;
/// The answer leaves out a File whose Chunks weigh more: claimed by itself, its
/// download resumes where it stopped, even in another process.
pub const MAX_CLOSURE_FILE_BYTES: u64 = 1024 * 1024;
/// One Zstandard frame of records.
pub const STEP_CLOSURE_MEDIA_TYPE: &str = "application/vnd.layrs.step-closure+zstd";
/// The longest line that introduces a record.
const MAX_LINE_BYTES: u64 = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StepClosureRequestType {
    #[serde(rename = "stepClosureRequest")]
    Request,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StepClosureRequest {
    pub protocol: SyncV3Protocol,
    #[serde(rename = "type")]
    pub message_type: StepClosureRequestType,
    pub space_id: SpaceId,
    /// Of the bootstrap that named the Steps.
    pub authorization_epoch: u64,
    pub wanted_step_ids: Vec<StepId>,
    /// Steps the client has with all that they include. Those this Space does
    /// not know are ignored.
    pub held_step_ids: Vec<StepId>,
    /// Records of the same answer the client has already read: they are left
    /// out, so an answer cut short goes on.
    pub received_objects: u64,
}

impl ValidateV3 for StepClosureRequest {
    fn validate_v3(&self) -> V3Result<()> {
        for (ids, field) in [
            (&self.wanted_step_ids, "wantedStepIds"),
            (&self.held_step_ids, "heldStepIds"),
        ] {
            if ids.len() > MAX_CLOSURE_STEP_IDS {
                return Err(V3ValidationError::new(
                    "limit_exceeded",
                    field,
                    format!("maximum is {MAX_CLOSURE_STEP_IDS}"),
                ));
            }
        }
        Ok(())
    }
}

/// The line that introduces a record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum Line {
    /// The canonical bytes of the object follow.
    Object { kind: ObjectKind, byte_length: u64 },
    /// Nothing follows. An answer without it was cut short.
    End { objects: u64 },
}

/// Writes the records of an answer.
pub struct ClosureWriter<W> {
    output: W,
    objects: u64,
}
impl<W: Write> ClosureWriter<W> {
    /// `objects` were written before, in an answer cut short.
    pub fn new(output: W, objects: u64) -> Self {
        Self { output, objects }
    }
    pub fn get_mut(&mut self) -> &mut W {
        &mut self.output
    }
    pub fn object(&mut self, kind: ObjectKind, bytes: &[u8]) -> io::Result<()> {
        self.line(&Line::Object {
            kind,
            byte_length: bytes.len() as u64,
        })?;
        self.objects += 1;
        self.output.write_all(bytes)
    }
    pub fn end(mut self) -> io::Result<W> {
        self.line(&Line::End {
            objects: self.objects,
        })?;
        Ok(self.output)
    }
    fn line(&mut self, line: &Line) -> io::Result<()> {
        serde_json::to_writer(&mut self.output, line)?;
        self.output.write_all(b"\n")
    }
}

/// Reads the records of an answer.
pub struct ClosureReader<R> {
    input: R,
    objects: u64,
}
impl<R: BufRead> ClosureReader<R> {
    /// `objects` were read before, from an answer cut short.
    pub fn new(input: R, objects: u64) -> Self {
        Self { input, objects }
    }
    /// Records read, those of the answer cut short included.
    pub fn objects(&self) -> u64 {
        self.objects
    }
    /// The next object, of at most `limit` bytes, or `None` after the last.
    /// `UnexpectedEof` means the answer was cut short.
    pub fn object(&mut self, limit: u64) -> io::Result<Option<(ObjectKind, Vec<u8>)>> {
        let mut line = Vec::new();
        (&mut self.input)
            .take(MAX_LINE_BYTES)
            .read_until(b'\n', &mut line)?;
        if line.last() != Some(&b'\n') {
            return Err(match line.len() as u64 {
                MAX_LINE_BYTES => invalid("record line exceeds limits"),
                _ => io::ErrorKind::UnexpectedEof.into(),
            });
        }
        match serde_json::from_slice(&line).map_err(|_| invalid("unknown record"))? {
            Line::End { objects } if objects == self.objects => Ok(None),
            Line::End { .. } => Err(invalid("records are missing")),
            Line::Object { byte_length, .. } if byte_length > limit => {
                Err(invalid("object exceeds limits"))
            }
            Line::Object { kind, byte_length } => {
                let mut bytes = Vec::new();
                (&mut self.input)
                    .take(byte_length)
                    .read_to_end(&mut bytes)?;
                if bytes.len() as u64 != byte_length {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                self.objects += 1;
                Ok(Some((kind, bytes)))
            }
        }
    }
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn records() -> Vec<u8> {
        let mut writer = ClosureWriter::new(Vec::new(), 0);
        writer.object(ObjectKind::Tree, b"tree\nbytes").unwrap();
        writer.object(ObjectKind::Chunk, b"").unwrap();
        writer.end().unwrap()
    }
    fn read(bytes: &[u8]) -> io::Result<Vec<(ObjectKind, Vec<u8>)>> {
        let mut reader = ClosureReader::new(bytes, 0);
        let mut objects = Vec::new();
        while let Some(object) = reader.object(10)? {
            objects.push(object);
        }
        Ok(objects)
    }

    #[test]
    fn an_answer_is_read_whole_or_known_to_be_cut_short() {
        let bytes = records();
        let objects = [
            (ObjectKind::Tree, b"tree\nbytes".to_vec()),
            (ObjectKind::Chunk, Vec::new()),
        ];
        assert_eq!(read(&bytes).unwrap(), objects);
        for length in 0..bytes.len() {
            let error = read(&bytes[..length]).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof, "{length}");
        }
    }

    #[test]
    fn a_record_that_is_missing_unknown_or_too_long_is_refused() {
        let mut missing = ClosureWriter::new(Vec::new(), 1);
        missing.object(ObjectKind::Tree, b"tree").unwrap();
        let mut long = ClosureWriter::new(Vec::new(), 0);
        long.object(ObjectKind::Tree, &[0; 11]).unwrap();
        for bytes in [
            missing.end().unwrap(),
            long.end().unwrap(),
            b"{}\n".to_vec(),
            vec![b' '; 4096],
        ] {
            let error = read(&bytes).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        }
    }
}
