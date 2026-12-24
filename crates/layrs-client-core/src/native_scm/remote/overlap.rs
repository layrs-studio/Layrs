//! Transfers that overlap while their results stay in order.
use super::*;
use std::sync::mpsc::sync_channel;

/// Requests one client keeps in flight.
const TRANSFERS: usize = 16;

/// Runs `transfer` on several `jobs` at once and visits the results in the
/// order of the jobs. A worker waits until its last result is visited, so few
/// results are held at a time; the first error ends every worker.
pub(super) fn overlapped<J: Sync, T: Send>(
    jobs: &[J],
    transfer: impl Fn(&J) -> RemoteResult<T> + Sync,
    mut visit: impl FnMut(T) -> RemoteResult<()>,
) -> RemoteResult<()> {
    if let [job] = jobs {
        return visit(transfer(job)?);
    }
    let workers = jobs.len().min(TRANSFERS);
    std::thread::scope(|scope| {
        let results: Vec<_> = (0..workers)
            .map(|worker| {
                let (send, receive) = sync_channel(0);
                let transfer = &transfer;
                scope.spawn(move || {
                    for job in jobs.iter().skip(worker).step_by(workers) {
                        let result = transfer(job);
                        if result.is_err() | send.send(result).is_err() {
                            break;
                        }
                    }
                });
                receive
            })
            .collect();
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
        let slow_first = |job: &u64| {
            std::thread::sleep(Duration::from_millis(8 - job % 8));
            Ok(*job)
        };
        let mut visited = vec![];
        overlapped(&jobs, slow_first, |job| {
            visited.push(job);
            Ok(())
        })
        .unwrap();
        assert_eq!(visited, jobs);
        visited.clear();
        let refused = |job: &u64| match job {
            20 => Err(NativeRemoteError::Http(403)),
            job => slow_first(job),
        };
        let error = overlapped(&jobs, refused, |job| {
            visited.push(job);
            Ok(())
        });
        assert!(matches!(error, Err(NativeRemoteError::Http(403))));
        assert_eq!(visited, jobs[..20]);
    }
}
