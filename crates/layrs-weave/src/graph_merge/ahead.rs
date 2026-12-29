//! Lens calls started ahead of the walk that uses them.
//!
//! The planner walks the trees alone, in path order, and asks for one Lens
//! result at a time. Meanwhile the sandboxed calls of the files that follow run
//! on other threads, each in its own process with the limits of a call made
//! alone. A result is used only when its call succeeded for the exact request
//! the planner builds. Otherwise every call ahead is stopped and reaped, and the
//! planner makes its calls itself: the plan, the charges and the first error are
//! always those of the walk alone.
use super::*;
use std::collections::VecDeque;
use std::sync::{
    Arc, Mutex, PoisonError,
    atomic::{AtomicBool, Ordering},
    mpsc::{Receiver, Sender, channel},
};
use std::thread;

/// Processes that one merge runs at once, on a machine with as many CPUs.
const MAX_WORKERS: usize = 8;

pub(super) fn workers() -> usize {
    thread::available_parallelism().map_or(1, |cpus| cpus.get().min(MAX_WORKERS))
}

/// A file whose three contents the walk will hand to a Lens.
pub(super) struct LensFile {
    /// Without the contents.
    request: LensReconcileRequest,
    contents: [FileId; 3],
}

type Call = (LensReconcileRequest, Sender<FileMergePlan>);

/// The calls ahead of the walk. Dropping it stops them.
pub(super) struct Ahead {
    files: VecDeque<LensFile>,
    /// In path order; `None` for a call left to the planner.
    started: VecDeque<Option<Receiver<FileMergePlan>>>,
    calls: Sender<Call>,
    workers: usize,
    max_request_bytes: usize,
    cancelled: Arc<AtomicBool>,
}

/// Runs `walk` beside the calls of `files`, and returns once every thread has
/// ended.
pub(super) fn beside<T>(
    executor: Option<&dyn FileExecutor>,
    policy: FileMergePolicy,
    files: VecDeque<LensFile>,
    walk: impl FnOnce(Option<Ahead>) -> T,
) -> T {
    let Some(executor) = executor else {
        return walk(None);
    };
    let workers = executor.workers().min(files.len());
    if workers < 2 {
        return walk(None);
    }
    let (calls, queue) = channel::<Call>();
    let queue = Arc::new(Mutex::new(queue));
    let cancelled = Arc::new(AtomicBool::new(false));
    thread::scope(|scope| {
        let threads: Vec<_> = (0..workers)
            .map_while(|_| {
                let (queue, cancelled) = (queue.clone(), cancelled.clone());
                let work = move || {
                    let next = || queue.lock().unwrap_or_else(PoisonError::into_inner).recv();
                    while let Ok((request, result)) = next() {
                        if cancelled.load(Ordering::Relaxed) {
                            continue;
                        }
                        if let Ok(plan) = executor.reconcile(&request, policy, &cancelled) {
                            let _ = result.send(plan);
                        }
                    }
                };
                thread::Builder::new().spawn_scoped(scope, work).ok()
            })
            .collect();
        drop(queue);
        let output = walk((!threads.is_empty()).then(|| Ahead {
            files,
            started: VecDeque::new(),
            calls,
            workers: threads.len(),
            max_request_bytes: policy.limits.max_input_bytes,
            cancelled,
        }));
        for thread in threads {
            // A panicked call has sent no result: the planner made it again.
            let _ = thread.join();
        }
        output
    })
}

impl Ahead {
    /// The result of `request`, the next one of the walk. `None` leaves the call
    /// to the planner.
    pub(super) fn take(
        &mut self,
        request: &LensReconcileRequest,
        files: &Files,
    ) -> Option<FileMergePlan> {
        self.start(files);
        let call = self.started.pop_front().flatten();
        let plan = call
            .and_then(|call| call.recv().ok())
            .filter(|plan| plan.request == *request);
        if plan.is_none() {
            self.stop();
        }
        plan
    }

    fn start(&mut self, files: &Files) {
        // Enough for the other workers while one long call holds the walk.
        while self.started.len() < 2 * self.workers {
            let Some(file) = self.files.pop_front() else {
                return;
            };
            let call = self.request(file, files).and_then(|request| {
                let (result, receiver) = channel();
                self.calls.send((request, result)).ok()?;
                Some(receiver)
            });
            self.started.push_back(call);
        }
    }

    fn request(&self, file: LensFile, files: &Files) -> Option<LensReconcileRequest> {
        let mut contents = [vec![], vec![], vec![]];
        let mut left = self.max_request_bytes;
        for (content, id) in contents.iter_mut().zip(&file.contents) {
            let bytes = files.read_ahead(id)?;
            left = left.checked_sub(bytes.len())?;
            *content = bytes.to_vec();
        }
        Some(with_contents(file.request, contents))
    }

    fn stop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        self.files.clear();
        for call in self.started.drain(..).flatten() {
            let _ = call.recv();
        }
    }
}

impl Drop for Ahead {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Planner<'_> {
    /// The files that `tree` hands to a Lens, in its order: what `entry` decides
    /// for one base and two sides, without building anything.
    pub(super) fn lens_files(&self, steps: [&StepId; 3]) -> VecDeque<LensFile> {
        let mut found = VecDeque::new();
        let roots = steps.map(|id| self.objects.steps[id].root_tree_id());
        let [_, existing, incoming] = steps;
        self.find_lens_files("", roots, [existing, incoming], &mut found);
        found
    }

    fn find_lens_files(
        &self,
        prefix: &str,
        trees: [&TreeId; 3],
        sides: [&StepId; 2],
        found: &mut VecDeque<LensFile>,
    ) {
        let [bases, existing, incoming] = trees.map(|id| &self.objects.trees[id]);
        for base in bases.entries() {
            let name = base.name().as_str();
            let (Some(a), Some(b)) = (existing.entry_named(name), incoming.entry_named(name))
            else {
                continue;
            };
            let path = joined(prefix, name);
            if a == b || a == base || b == base || self.rename_overrides.contains_key(&path) {
                continue;
            }
            let targets = [base, a, b].map(TreeEntry::target);
            if let [Some(base), Some(a), Some(b)] = targets.map(TreeEntryTarget::tree_id) {
                self.find_lens_files(&path, [base, a, b], sides, found);
            } else if let [Some(base), Some(a), Some(b)] = targets.map(TreeEntryTarget::file_id) {
                let contents = [base, a, b];
                if merged_content(contents).is_some() {
                    continue;
                }
                // The walk meets the same error, and reports it.
                if let Ok(Some(request)) = self.lens_call(&path, contents, sides) {
                    let contents = contents.map(FileId::clone);
                    found.push_back(LensFile { request, contents });
                }
            }
        }
    }
}
