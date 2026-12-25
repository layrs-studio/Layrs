//! Raw Git objects, read one at a time and checked against their ids.
use super::*;
use std::{
    io::{BufRead, BufReader, Read, Write},
    process::{ChildStderr, ChildStdin, ChildStdout, Stdio},
    sync::mpsc,
    time::Instant,
};

pub(crate) const KINDS: [&str; 4] = ["commit", "tree", "blob", "tag"];

/// A live repository or a pinned scan.
pub(crate) trait ObjectSource {
    /// The kind of an object and its bytes, checked against its `id`.
    fn read(&mut self, id: &str) -> Result<(&'static str, Vec<u8>)>;
    /// Reads each of `ids` in turn.
    fn read_each(
        &mut self,
        ids: &[&str],
        mut each: impl FnMut(&str, &'static str, Vec<u8>) -> Result<()>,
    ) -> Result<()> {
        ids.iter().try_for_each(|id| {
            let (kind, bytes) = self.read(id)?;
            each(id, kind, bytes)
        })
    }
    fn object(&mut self, kind: &str, id: &str) -> Result<Vec<u8>> {
        let (actual, bytes) = self.read(id)?;
        if actual != kind {
            return Err(invalid("Git object kind mismatch"));
        }
        Ok(bytes)
    }
}

/// Objects asked for before the first is read: their ids fit in the smallest
/// pipe, so that asking never waits for a process that waits to be read.
const ASKED_TOGETHER: usize = 32;

/// One `git cat-file --batch` that is asked for objects as they are needed: a
/// history of any size passes through with a single object in memory.
pub(crate) struct ObjectReader<'a> {
    git: &'a process::Git,
    requests: ChildStdin,
    answers: BufReader<ChildStdout>,
    errors: ChildStderr,
    /// Stops the process at the deadline, or once the sender is dropped.
    watcher: Option<(mpsc::Sender<()>, std::thread::JoinHandle<()>)>,
}
impl Drop for ObjectReader<'_> {
    fn drop(&mut self) {
        if let Some((stop, watcher)) = self.watcher.take() {
            drop(stop);
            let _ = watcher.join();
        }
    }
}
impl ObjectSource for ObjectReader<'_> {
    fn read(&mut self, id: &str) -> Result<(&'static str, Vec<u8>)> {
        self.ask(&[id])?;
        self.answer(id)
    }
    fn read_each(
        &mut self,
        ids: &[&str],
        mut each: impl FnMut(&str, &'static str, Vec<u8>) -> Result<()>,
    ) -> Result<()> {
        for asked in ids.chunks(ASKED_TOGETHER) {
            self.ask(asked)?;
            for id in asked {
                let (kind, bytes) = self.answer(id)?;
                each(id, kind, bytes)?;
            }
        }
        Ok(())
    }
}
impl<'a> ObjectReader<'a> {
    /// Reads the objects of `git` until its deadline.
    pub(crate) fn open(git: &'a process::Git) -> Result<Self> {
        let mut running = git.spawn(&["cat-file", "--batch"], Stdio::piped())?;
        let requests = running.child.stdin.take().expect("piped stdin");
        let answers = running.child.stdout.take().expect("piped stdout");
        let errors = running.child.stderr.take().expect("piped stderr");
        let left = git.deadline.saturating_duration_since(Instant::now());
        let (stop, stopped) = mpsc::channel::<()>();
        let watcher = std::thread::spawn(move || {
            let _ = stopped.recv_timeout(left);
            drop(running);
        });
        Ok(Self {
            git,
            requests,
            answers: BufReader::new(answers),
            errors,
            watcher: Some((stop, watcher)),
        })
    }
    fn ask(&mut self, ids: &[&str]) -> Result<()> {
        let mut request = String::new();
        for id in ids {
            request.push_str(hex_id(id)?);
            request.push('\n');
        }
        // A process that is gone says why where its answer is read.
        let _ = self.requests.write_all(request.as_bytes());
        Ok(())
    }
    fn answer(&mut self, id: &str) -> Result<(&'static str, Vec<u8>)> {
        let answer = self.read_answer(id);
        // The process is stopped there: what broke is only the consequence.
        if answer.is_err() && Instant::now() >= self.git.deadline {
            return Err(BridgeError::Timeout);
        }
        answer
    }
    fn read_answer(&mut self, id: &str) -> Result<(&'static str, Vec<u8>)> {
        let mut header = Vec::new();
        (&mut self.answers)
            .take(128)
            .read_until(b'\n', &mut header)?;
        if header.is_empty() {
            let mut reason = Vec::new();
            let errors = &mut self.errors;
            errors.take(process::MAX_ERRORS).read_to_end(&mut reason)?;
            return Err(BridgeError::Git(
                String::from_utf8_lossy(&reason).into_owned(),
            ));
        }
        let fields = utf8(&header)?.trim_end().split(' ').collect::<Vec<_>>();
        let kind = KINDS.iter().find(|kind| fields.get(1) == Some(kind));
        let (Some(kind), [answered, _, size]) = (kind, fields.as_slice()) else {
            return Err(invalid(format!("Git object {id} is missing")));
        };
        if *answered != id {
            return Err(invalid("batch object binding"));
        }
        let size: usize = size.parse().map_err(invalid)?;
        if size > MAX_OBJECT_BYTES {
            return Err(more_than(
                MAX_OBJECT_BYTES,
                &format!("bytes in {kind} {id}"),
            ));
        }
        let mut bytes = vec![0; size + 1];
        self.answers.read_exact(&mut bytes)?;
        if bytes.pop() != Some(b'\n') {
            return Err(invalid("batch content framing"));
        }
        verify_git_id(kind, id, &bytes)?;
        Ok((kind, bytes))
    }
}

pub(crate) fn verify_git_id(kind: &str, id: &str, bytes: &[u8]) -> Result<()> {
    if git_id(kind, bytes, id.len()) != id {
        return Err(invalid("Git object digest mismatch"));
    }
    Ok(())
}

/// The id Git gives an object: SHA-1 where ids have 40 digits, else SHA-256.
pub(crate) fn git_id(kind: &str, bytes: &[u8], digits: usize) -> String {
    use sha2::Digest;
    let header = format!("{kind} {}\0", bytes.len());
    if digits == 40 {
        let mut hash = sha1::Sha1::new();
        hash.update(header.as_bytes());
        hash.update(bytes);
        format!("{:x}", hash.finalize())
    } else {
        let mut hash = sha2::Sha256::new();
        hash.update(header.as_bytes());
        hash.update(bytes);
        format!("{:x}", hash.finalize())
    }
}
