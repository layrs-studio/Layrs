//! Transfers that overlap while their results stay in order.
use super::*;
use std::sync::{mpsc::sync_channel, Condvar, Mutex};
use std::time::Instant;

/// Requests one client keeps in flight.
const TRANSFERS: usize = 16;
/// Bytes they carry together at first when each has two minutes, and in
/// proportion to another timeout: each then ends within its own on a slow link,
/// which a receive shares between its plans and the objects they name. A larger
/// object goes alone.
const IN_FLIGHT: u64 = 1024 * 1024;
/// Bytes they carry together once the link has shown it is quick.
const MOST_IN_FLIGHT: u64 = 16 * 1024 * 1024;

/// What a link carries. Jobs start in their order.
struct Link {
    /// Bytes carried together until the link has shown it is quick.
    least: u64,
    /// How soon a transfer ends when there is room for more bytes.
    quick: Duration,
    state: Mutex<Carried>,
    changed: Condvar,
}
struct Carried {
    next: usize,
    bytes: u64,
    most: u64,
    closed: bool,
}
/// The room one job takes.
struct Share<'a> {
    link: &'a Link,
    bytes: u64,
    /// When it filled the link.
    filled: Option<Instant>,
}

impl Link {
    /// Waits for the turn of `job`, and for room for its `bytes` by then.
    fn share(&self, job: usize, bytes: impl Fn() -> u64) -> RemoteResult<Share<'_>> {
        let mut size = 0;
        let waits = |now: &mut Carried| {
            if now.closed || now.next != job {
                return !now.closed;
            }
            size = bytes();
            now.bytes > 0 && now.bytes + size > now.most
        };
        let now = self
            .state
            .lock()
            .map_err(|_| NativeRemoteError::Transport)?;
        let now = self.changed.wait_while(now, waits);
        if now.map_err(|_| NativeRemoteError::Transport)?.closed {
            return Err(NativeRemoteError::Transport);
        }
        let mut filled = None;
        self.update(|now| {
            now.next += 1;
            now.bytes += size;
            filled = (now.bytes > now.most / 2).then(Instant::now);
        });
        Ok(Share {
            link: self,
            bytes: size,
            filled,
        })
    }
    fn update(&self, change: impl FnOnce(&mut Carried)) {
        if let Ok(mut now) = self.state.lock() {
            change(&mut now);
        }
        self.changed.notify_all();
    }
}
impl Drop for Share<'_> {
    fn drop(&mut self) {
        self.link.update(|now| {
            now.bytes -= self.bytes;
            now.most = match self.filled {
                None => now.most,
                Some(since) if since.elapsed() > self.link.quick => self.link.least,
                Some(_) => (now.most + self.bytes).min(MOST_IN_FLIGHT),
            };
        });
    }
}

/// Ends the jobs that wait once the results are no longer visited.
struct Close<'a>(&'a Link);
impl Drop for Close<'_> {
    fn drop(&mut self) {
        self.0.update(|now| now.closed = true);
    }
}

/// Runs `transfer` on several `jobs` at once, as far as the link has room for
/// the `bytes` of each, and visits the results in the order of the jobs. A
/// worker waits until its last result is visited, so few results are held at a
/// time; the first error ends every worker. `timeout` is that of one transfer.
pub(super) fn overlapped<J: Sync, T: Send>(
    timeout: Duration,
    jobs: &[J],
    bytes: impl Fn(&J) -> u64 + Sync,
    transfer: impl Fn(&J) -> RemoteResult<T> + Sync,
    mut visit: impl FnMut(T) -> RemoteResult<()>,
) -> RemoteResult<()> {
    if let [job] = jobs {
        return visit(transfer(job)?);
    }
    let workers = jobs.len().min(TRANSFERS);
    let least = IN_FLIGHT * timeout.as_millis() as u64 / 120_000;
    let link = Link {
        least,
        quick: timeout / 30,
        state: Mutex::new(Carried {
            next: 0,
            bytes: 0,
            most: least,
            closed: false,
        }),
        changed: Condvar::new(),
    };
    std::thread::scope(|scope| {
        let results: Vec<_> = (0..workers)
            .map(|worker| {
                let (send, receive) = sync_channel(0);
                let (link, bytes, transfer) = (&link, &bytes, &transfer);
                scope.spawn(move || {
                    for (n, job) in jobs.iter().enumerate().skip(worker).step_by(workers) {
                        let share = link.share(n, || bytes(job));
                        let result = share.and_then(|_share| transfer(job));
                        if result.is_err() | send.send(result).is_err() {
                            break;
                        }
                    }
                });
                receive
            })
            .collect();
        let _close = Close(&link);
        (0..jobs.len()).try_for_each(|job| {
            let result = results[job % workers].recv();
            visit(result.map_err(|_| NativeRemoteError::Transport)??)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn results_are_visited_in_order_and_nothing_follows_the_first_error() {
        let jobs: Vec<u64> = (0..50).collect();
        let timeout = Duration::from_secs(30);
        let ended = Mutex::new(0);
        let changed = Condvar::new();
        // The first ends after all those that fly beside it.
        let first_last = |job: &u64| {
            let mut now = ended.lock().unwrap();
            if *job == 0 {
                let beside = |ended: &mut usize| *ended < TRANSFERS - 1;
                let waited = changed.wait_timeout_while(now, timeout, beside).unwrap();
                assert!(!waited.1.timed_out(), "transfers do not overlap");
                now = waited.0;
            }
            *now += 1;
            changed.notify_all();
            Ok(*job)
        };
        let mut visited = vec![];
        overlapped(
            timeout,
            &jobs,
            |_| 1,
            first_last,
            |job| {
                visited.push(job);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(visited, jobs);
        visited.clear();
        let refused = |job: &u64| match job {
            20 => Err(NativeRemoteError::Http(403)),
            job => first_last(job),
        };
        let error = overlapped(
            timeout,
            &jobs,
            |_| 1,
            refused,
            |job| {
                visited.push(job);
                Ok(())
            },
        );
        assert!(matches!(error, Err(NativeRemoteError::Http(403))));
        assert_eq!(visited, jobs[..20]);
    }
    #[test]
    fn a_link_carries_more_bytes_once_quick_and_a_large_object_alone() {
        const MIB: u64 = 1024 * 1024;
        let sizes = [1, 1, 1, 7, 1, 1, 1, 1, 9, 9, 1, 1, 1, 1, 1, 1];
        let jobs: Vec<_> = (0..64).map(|job| sizes[job % 16] * MIB).collect();
        // Too slow for two at once, then quick.
        for (timeout, limit) in [(0, 0), (30, MOST_IN_FLIGHT)] {
            let flying = Mutex::new((0, 0));
            let most = Mutex::new(0);
            let fly = |bytes: &u64| {
                let mut now = flying.lock().unwrap();
                *now = (now.0 + 1, now.1 + bytes);
                if now.0 > 1 {
                    let mut most = most.lock().unwrap();
                    *most = now.1.max(*most);
                }
                drop(now);
                std::thread::sleep(Duration::from_millis(5));
                let mut now = flying.lock().unwrap();
                *now = (now.0 - 1, now.1 - bytes);
                Ok(*bytes)
            };
            let mut visited = vec![];
            let visit = |bytes| {
                visited.push(bytes);
                Ok(())
            };
            overlapped(Duration::from_secs(timeout), &jobs, |b| *b, fly, visit).unwrap();
            assert_eq!(visited, jobs);
            let most = *most.lock().unwrap();
            assert!(most <= limit && (limit == 0 || most > IN_FLIGHT));
        }
        // What still waits for room when the first error comes never starts.
        let started = Mutex::new(0);
        let refused = |_: &u64| -> RemoteResult<()> {
            *started.lock().unwrap() += 1;
            std::thread::sleep(Duration::from_millis(20));
            Err(NativeRemoteError::Http(403))
        };
        let error = overlapped(Duration::ZERO, &[9 * MIB; 60], |b| *b, refused, Ok);
        assert!(matches!(error, Err(NativeRemoteError::Http(403))));
        assert!(*started.lock().unwrap() < TRANSFERS);
    }
}
