//! Writes a file whose content is known in advance.
use layrs_core::scm::{FileId, FileIdHasher};
use std::io::{self, Write};

/// Passes a file's bytes on and proves them: `finish` succeeds only when the
/// output took exactly the bytes of `expected`.
pub(crate) struct VerifiedWriter<'a> {
    output: &'a mut dyn Write,
    hasher: FileIdHasher,
    expected: &'a FileId,
    length: u64,
    written: u64,
    failed: bool,
}

impl<'a> VerifiedWriter<'a> {
    pub(crate) fn new(output: &'a mut dyn Write, expected: &'a FileId, length: u64) -> Self {
        Self {
            output,
            hasher: FileIdHasher::new(),
            expected,
            length,
            written: 0,
            failed: false,
        }
    }

    pub(crate) fn finish(self) -> io::Result<()> {
        if self.failed || self.written != self.length || &self.hasher.finish() != self.expected {
            return Err(io::Error::other(
                "the bytes written do not match the file's expected FileId and length",
            ));
        }
        Ok(())
    }
}

impl Write for VerifiedWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.failed || bytes.len() as u64 > self.length.saturating_sub(self.written) {
            self.failed = true;
            return Err(io::Error::other(
                "the file is longer than its expected length",
            ));
        }
        match self.output.write(bytes) {
            Ok(count) => {
                self.hasher.update(&bytes[..count]);
                self.written += count as u64;
                Ok(count)
            }
            Err(error) => {
                self.failed = true;
                Err(error)
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.flush().inspect_err(|_| self.failed = true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corruption_truncation_overrun_and_ignored_errors_are_refused() {
        let id = FileId::from_bytes(b"abcd");
        for bytes in [&b"abc"[..], &b"abce"[..]] {
            let mut sink = Vec::new();
            let mut writer = VerifiedWriter::new(&mut sink, &id, 4);
            writer.write_all(bytes).unwrap();
            assert!(writer.finish().is_err());
        }
        let mut sink = Vec::new();
        let mut writer = VerifiedWriter::new(&mut sink, &id, 4);
        writer.write_all(b"abcd").unwrap();
        assert!(writer.write(b"e").is_err());
        assert!(
            writer.finish().is_err(),
            "ignoring the write error must not admit the file"
        );
        assert_eq!(sink, b"abcd");
        let mut sink = Vec::new();
        let mut writer = VerifiedWriter::new(&mut sink, &id, 4);
        writer.write_all(b"ab").unwrap();
        writer.write_all(b"cd").unwrap();
        writer.finish().unwrap();
    }
}
