//! Bounded ranged downloads. No native Store capability survives a network call.
use super::*;
use std::io::{Seek, SeekFrom};
use std::time::Instant;

const SEGMENT_BYTES: u64 = 1024 * 1024;
const MAX_FAILURES: usize = 3;
const MAX_RENEWALS: usize = 2;
const OBJECT_DEADLINE: Duration = Duration::from_secs(120);
pub(super) const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[path = "download_local.rs"]
pub(super) mod local;

/// One object on its way: what has arrived in `spool`, and until when to wait.
struct Transfer {
    cap: DownloadCapability,
    spool: File,
    offset: u64,
    resume: Option<download_resume::Resume>,
    deadline: Instant,
}

impl NativeRemote {
    pub(super) fn download_object(
        &self,
        cap: &DownloadCapability,
        mut renew: impl FnMut(Duration) -> RemoteResult<DownloadCapability>,
    ) -> RemoteResult<CanonicalObject> {
        self.transfer_check()?;
        if cap.descriptor.encoded_byte_len > MAX_OBJECT
            || cap.descriptor.canonical_byte_len > MAX_OBJECT
        {
            return Err(NativeRemoteError::Invalid("download exceeds limits"));
        }
        let mut transfer = self.start_download(cap)?;
        let total = cap.descriptor.encoded_byte_len;
        let mut failures = 0;
        let mut renewals = 0;
        loop {
            self.transfer_check()?;
            let remaining = transfer.remaining()?;
            let received = match self.receive_segment(&mut transfer, remaining) {
                Err(error)
                    if renewals < MAX_RENEWALS
                        && download_refresh::expired_download(&error, &transfer.cap) =>
                {
                    self.transfer_check()?;
                    transfer.renew(renew(transfer.remaining()?)?)?;
                    renewals += 1;
                    continue;
                }
                received => received,
            };
            transfer.checkpoint(&received)?;
            match self.transfer_result(received) {
                Ok(()) if transfer.offset == total => break,
                Ok(()) => (),
                Err(NativeRemoteError::Transport) if failures < MAX_FAILURES => {
                    failures += 1;
                    transfer.step_back()?;
                }
                Err(error) => return Err(error),
            }
        }
        self.transfer_check()?;
        transfer.finish()
    }

    /// Continues after the bytes that an earlier attempt has kept.
    fn start_download(&self, cap: &DownloadCapability) -> RemoteResult<Transfer> {
        let deadline = Instant::now() + OBJECT_DEADLINE;
        let mut spool = temporary_file()?;
        let resume = self.resume_download(cap, &mut spool)?;
        let mut offset = resume.as_ref().map_or(0, |r| r.offset);
        // Even a complete cached prefix needs a fresh authorized response.
        // Never treat local checkpoint data as an authorization capability.
        if offset == cap.descriptor.encoded_byte_len && offset != 0 {
            offset -= 1;
            spool.seek(SeekFrom::Start(offset))?;
        }
        Ok(Transfer {
            cap: cap.clone(),
            spool,
            offset,
            resume,
            deadline,
        })
    }

    fn receive_segment(&self, transfer: &mut Transfer, remaining: Duration) -> RemoteResult<()> {
        let (cap, offset) = (&transfer.cap, transfer.offset);
        let total = cap.descriptor.encoded_byte_len;
        let ranged = transfer.is_ranged();
        let end = if ranged {
            (offset + SEGMENT_BYTES).min(total)
        } else {
            total
        };
        let mut request = self
            .http
            .get(self.transfer_url(&cap.download_url)?)
            .bearer_auth(&cap.token)
            .timeout(remaining.min(REQUEST_TIMEOUT));
        if ranged {
            let range = format!("bytes={offset}-{}", end - 1);
            request = request.header(reqwest::header::RANGE, range);
        }
        let response = request.send().map_err(|_| NativeRemoteError::Transport)?;
        let mut response = checked(response)?;
        let (status, headers) = (response.status(), response.headers());
        validate_framing(status, headers, ranged, offset, end, total)?;
        copy_segment(
            &mut response,
            &mut transfer.spool,
            &mut transfer.offset,
            end,
            self.transfer.as_ref(),
        )
    }
}

impl Transfer {
    fn is_ranged(&self) -> bool {
        self.cap.accept_ranges && self.cap.descriptor.encoded_byte_len != 0
    }

    fn remaining(&self) -> RemoteResult<Duration> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(NativeRemoteError::Transport);
        }
        Ok(remaining)
    }

    /// Goes on with `next`, which must grant exactly what the expired one did.
    fn renew(&mut self, next: DownloadCapability) -> RemoteResult<()> {
        let cap = &self.cap;
        if next.descriptor != cap.descriptor
            || next.claim != cap.claim
            || next.claim_digest != cap.claim_digest
            || next.principal_id != cap.principal_id
            || next.space_id != cap.space_id
            || next.authorization_epoch != cap.authorization_epoch
            || next.accept_ranges != cap.accept_ranges
        {
            return Err(NativeRemoteError::Invalid(
                "download renewal changed capability binding",
            ));
        }
        if let Some(resume) = &mut self.resume {
            resume.renewed(&next);
        }
        self.cap = next;
        Ok(())
    }

    /// Keeps the progress even when a connection or the process is about to
    /// stop. A malformed response never becomes a checkpoint.
    fn checkpoint(&mut self, received: &RemoteResult<()>) -> RemoteResult<()> {
        let complete = self.offset == self.cap.descriptor.encoded_byte_len;
        let sound = match received {
            Ok(()) => !complete,
            Err(error) => matches!(
                error,
                NativeRemoteError::Transport | NativeRemoteError::Cancelled
            ),
        };
        if let (true, Some(resume)) = (sound, &mut self.resume) {
            resume.save(&mut self.spool, self.offset)?;
        }
        Ok(())
    }

    /// The place from which to ask again after a failed response.
    fn step_back(&mut self) -> RemoteResult<()> {
        if !self.is_ranged() {
            // A peer which did not authorize ranges must restart the object;
            // it may never append a full response to a prefix.
            self.offset = 0;
        } else if self.offset == self.cap.descriptor.encoded_byte_len {
            // All bytes arrived but EOF was not authenticated by the HTTP
            // stack. Recheck the last byte on a new range.
            self.offset -= 1;
        } else {
            return Ok(());
        }
        self.spool.set_len(self.offset)?;
        self.spool.seek(SeekFrom::Start(self.offset))?;
        Ok(())
    }

    /// The object, verified, whose checkpoints are then of no more use.
    fn finish(mut self) -> RemoteResult<CanonicalObject> {
        let descriptor = &self.cap.descriptor;
        self.spool.seek(SeekFrom::Start(0))?;
        let mut bytes = Vec::new();
        let limit = descriptor.canonical_byte_len + 1;
        match descriptor.compression {
            Compression::Identity => {
                self.spool.take(limit).read_to_end(&mut bytes)?;
            }
            Compression::Zstd => {
                zstd::stream::read::Decoder::new(self.spool)?
                    .take(limit)
                    .read_to_end(&mut bytes)?;
            }
        }
        if let Some(resume) = self.resume {
            resume.clear()?;
        }
        if bytes.len() as u64 != descriptor.canonical_byte_len {
            return Err(NativeRemoteError::Invalid("decoded length mismatch"));
        }
        let object = decode(descriptor.kind, &bytes)?;
        if object.object_id().as_str() != descriptor.object_id.as_str() {
            return Err(NativeRemoteError::Invalid(
                "download content identity mismatch",
            ));
        }
        Ok(object)
    }
}

fn validate_framing(
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
    ranged: bool,
    start: u64,
    end: u64,
    total: u64,
) -> RemoteResult<()> {
    let expected_status = if ranged {
        reqwest::StatusCode::PARTIAL_CONTENT
    } else {
        reqwest::StatusCode::OK
    };
    let one = |name| {
        let mut values = headers.get_all(name).iter();
        let value = values.next().and_then(|v| v.to_str().ok());
        if values.next().is_some() {
            None
        } else {
            value
        }
    };
    if status != expected_status
        || one(reqwest::header::CONTENT_LENGTH).and_then(|v| v.parse::<u64>().ok())
            != Some(end - start)
        || (headers.contains_key(reqwest::header::CONTENT_ENCODING)
            && one(reqwest::header::CONTENT_ENCODING) != Some("identity"))
    {
        return Err(NativeRemoteError::Invalid(
            "download response framing mismatch",
        ));
    }
    if ranged {
        let expected = format!("bytes {start}-{}/{total}", end - 1);
        if one(reqwest::header::CONTENT_RANGE) != Some(expected.as_str()) {
            return Err(NativeRemoteError::Invalid(
                "download content range mismatch",
            ));
        }
    } else if headers.contains_key(reqwest::header::CONTENT_RANGE) {
        return Err(NativeRemoteError::Invalid("unexpected download range"));
    }
    Ok(())
}

#[cfg(test)]
#[path = "download_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "download_reuse_tests.rs"]
mod reuse_tests;

fn copy_segment(
    response: &mut impl Read,
    spool: &mut File,
    offset: &mut u64,
    end: u64,
    control: Option<&NativeTransferControl>,
) -> RemoteResult<()> {
    let mut buffer = [0u8; 16 * 1024];
    loop {
        if let Some(control) = control {
            control.check()?;
        }
        let limit = (end - *offset + 1).min(buffer.len() as u64) as usize;
        let count = response
            .read(&mut buffer[..limit])
            .map_err(|_| NativeRemoteError::Transport)?;
        if count == 0 {
            return if *offset == end {
                Ok(())
            } else {
                Err(NativeRemoteError::Transport)
            };
        }
        if count as u64 > end - *offset {
            return Err(NativeRemoteError::Invalid(
                "download exceeds declared segment",
            ));
        }
        spool.write_all(&buffer[..count])?;
        *offset += count as u64;
    }
}

/// An anonymous/private spool, removed on close (also on normal early return).
/// It carries object bytes only, never credentials or capability tokens.
pub(super) fn temporary_file() -> RemoteResult<File> {
    Ok(layrs_store_local::private_spool_file()?)
}
