//! Lens calls started ahead of the walk: they change when a call runs, never
//! what is planned, charged or reported.
use super::lazy::{lazy, snapshot};
use super::*;
use crate::reconciliation::NativeLens;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Calls {
    paths: Mutex<Vec<String>>,
    running: AtomicUsize,
    peak: AtomicUsize,
    finished: AtomicUsize,
}

/// The built-in Lens behind a `hook`, which gets the path, how many times that
/// path was called before, all the calls and the flag of this one.
struct Fake<F> {
    workers: usize,
    calls: Calls,
    hook: F,
}
impl<F: Fn(&str, usize, &Calls, &AtomicBool) -> MergeResult<()> + Sync> Fake<F> {
    fn new(workers: usize, hook: F) -> Self {
        Self {
            workers,
            calls: Calls::default(),
            hook,
        }
    }
    fn plan(
        &self,
        (objects, a, b): &(MergeObjects, StepId, StepId),
        max_input_bytes: usize,
    ) -> MergeResult<GraphMergePlan> {
        let (without, source) = lazy(objects);
        let limits = GraphMergeLimits {
            max_input_bytes,
            ..GraphMergeLimits::default()
        };
        let heads = [a, b].map(std::slice::from_ref);
        let plan = plan_with(Some(self), &without, Some(&source), heads, policy(), limits);
        assert_eq!(
            self.calls.running.load(SeqCst),
            0,
            "a call outlives the plan"
        );
        plan
    }
    fn paths(&self) -> Vec<String> {
        self.calls.paths.lock().unwrap().clone()
    }
}
impl<F: Fn(&str, usize, &Calls, &AtomicBool) -> MergeResult<()> + Sync> FileExecutor for Fake<F> {
    fn profile(&self) -> Option<EnforcedProfile> {
        None
    }
    fn lens_for(&self, path: &str) -> Option<LensPin> {
        let text = reconciliation::native_manifest(NativeLens::Text).pin();
        text.filter(|_| path.ends_with(".txt"))
    }
    fn implementation_digest(&self, pin: &LensPin) -> Option<String> {
        Some(pin.digest.clone())
    }
    fn workers(&self) -> usize {
        self.workers
    }
    fn reconcile(
        &self,
        request: &LensReconcileRequest,
        policy: FileMergePolicy,
        cancelled: &AtomicBool,
    ) -> MergeResult<FileMergePlan> {
        let calls = &self.calls;
        let before = {
            let mut paths = calls.paths.lock().unwrap();
            paths.push(request.path.clone());
            paths.iter().filter(|path| **path == request.path).count() - 1
        };
        let running = calls.running.fetch_add(1, SeqCst) + 1;
        calls.peak.fetch_max(running, SeqCst);
        let result = (self.hook)(&request.path, before, calls, cancelled);
        calls.finished.fetch_add(1, SeqCst);
        calls.running.fetch_sub(1, SeqCst);
        result?;
        reconciliation::reconcile_file(request, policy)
            .map_err(|error| invalid(format!("{error:?}")))
    }
}

/// A merge with a Lens for `.txt` files.
pub(super) fn with_lens(objects: &MergeObjects, one: &StepId, other: &StepId) -> GraphMergePlan {
    let lens = Fake::new(1, |_, _, _, _| Ok(()));
    let heads = [one, other].map(std::slice::from_ref);
    let limits = GraphMergeLimits::default();
    plan_with(Some(&lens), objects, None, heads, policy(), limits).unwrap()
}

fn wait_until(what: &str, done: impl Fn() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(20), "{what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// `count` text files that both sides changed, one in three in conflict, among
/// files that no Lens may see.
fn repository(count: usize) -> (MergeObjects, StepId, StepId) {
    repository_with(count, "")
}
/// As `repository`, with `extra` more in the text file that comes first.
fn repository_with(count: usize, extra: &str) -> (MergeObjects, StepId, StepId) {
    let mut objects = MergeObjects::default();
    let text = |i: usize, first: &str, last: &str| format!("{first}{i}\nb\nc\n{last}\n");
    let path = |i: usize| format!("dir{}/f{i:02}.txt", i % 3);
    let mut sides = [(); 3].map(|()| BTreeMap::new());
    for i in 0..count {
        let last = if i % 4 == 0 { "B" } else { "a" };
        let contents = [text(i, "a", "z"), text(i, "A", "z"), text(i, last, "Z")];
        for (files, content) in sides.iter_mut().zip(contents) {
            let extra = if i == 0 { extra } else { "" };
            files.insert(path(i), (content + extra).into_bytes());
        }
    }
    for (name, contents) in [
        ("binary.bin", ["0", "1", "2"].map(Some)),
        ("dir0/kept.txt", ["same"; 3].map(Some)),
        ("dir1/left.txt", ["old", "new", "old"].map(Some)),
        ("dir1/both.txt", ["old", "new", "new"].map(Some)),
        ("dir2/deleted.txt", [Some("old"), None, Some("new")]),
        ("dir2/added.txt", [None, Some("one"), Some("two")]),
    ] {
        for (files, content) in sides.iter_mut().zip(contents) {
            if let Some(content) = content {
                files.insert(name.to_owned(), content.as_bytes().to_vec());
            }
        }
    }
    let base = snapshot(&mut objects, &sides[0], &[]);
    let [a, b] = [1, 2].map(|i| snapshot(&mut objects, &sides[i], std::slice::from_ref(&base)));
    (objects, a, b)
}

#[test]
fn a_plan_does_not_depend_on_the_calls_ahead_or_on_their_order() {
    let input = repository(12);
    let alone = Fake::new(1, |_, _, _, _| Ok(()));
    let expected = alone.plan(&input, 1 << 20).unwrap();
    let in_path_order = alone.paths();
    assert_eq!(in_path_order.len(), 12);
    assert!(in_path_order.is_sorted());

    let ahead = Fake::new(4, |path, _, calls, _| {
        wait_until("a second call beside", || calls.peak.load(SeqCst) >= 2);
        if path == in_path_order[0] {
            wait_until("the calls that follow", || calls.finished.load(SeqCst) >= 4);
        }
        Ok(())
    });
    let plan = ahead.plan(&input, 1 << 20).unwrap();
    assert_eq!(format!("{plan:?}"), format!("{expected:?}"));
    let installed = |plan: GraphMergePlan| canonical_json(&plan.installation_bundle().unwrap());
    assert_eq!(installed(plan).unwrap(), installed(expected).unwrap());
    let mut paths = ahead.paths();
    paths.sort();
    assert_eq!(paths, in_path_order);
    assert!(ahead.calls.peak.load(SeqCst) <= 4);
}

#[test]
fn the_input_budget_is_the_same_with_calls_ahead() {
    let input = repository(12);
    let outcome = |workers, limit| {
        let plan = Fake::new(workers, |_, _, _, _| Ok(())).plan(&input, limit);
        plan.map(|plan| plan.step().clone())
    };
    // The smallest budget that is enough without calls ahead.
    let (mut low, mut high) = (0, 1 << 20);
    while low + 1 < high {
        let middle = (low + high) / 2;
        match outcome(1, middle) {
            Ok(_) => high = middle,
            Err(_) => low = middle,
        }
    }
    for limit in [low, high, high - 100, high - 400] {
        assert_eq!(outcome(4, limit), outcome(1, limit), "{limit}");
    }
    assert!(outcome(4, high).is_ok());
    assert_eq!(outcome(4, low), Err(GraphMergeError::Limit("input bytes")));
}

#[test]
fn the_first_error_in_path_order_is_reported_once_the_calls_ahead_are_stopped() {
    let input = repository(12);
    let failing = ["dir0/f03.txt", "dir0/f06.txt"];
    let fake = Fake::new(4, |path, before, calls, cancelled| {
        if path == failing[0] && before == 0 {
            wait_until("the later failure", || {
                calls.finished.load(SeqCst) >= 2 && calls.running.load(SeqCst) == 4
            });
        } else if path == failing[0] {
            assert_eq!(calls.running.load(SeqCst), 1, "made again, alone");
            assert!(!cancelled.load(SeqCst));
        } else if path != failing[1] && path != "dir0/f00.txt" {
            wait_until("cancellation", || cancelled.load(SeqCst));
            return Err(invalid("cancelled"));
        }
        if failing.contains(&path) {
            return Err(invalid(path));
        }
        Ok(())
    });
    assert_eq!(fake.plan(&input, 1 << 20).unwrap_err(), invalid(failing[0]));
}

#[test]
fn a_file_too_large_for_a_call_ahead_is_left_to_the_walk_alone() {
    let input = repository_with(12, &"long\n".repeat(300_000));
    let expected = Fake::new(1, |_, _, _, _| Ok(())).plan(&input, 1 << 24);
    let fake = Fake::new(4, |path, _, calls, cancelled| {
        if path == "dir0/f00.txt" {
            // Long enough for calls ahead to start, had they not been stopped.
            std::thread::sleep(Duration::from_millis(50));
            assert_eq!(calls.running.load(SeqCst), 1);
        } else if !cancelled.load(SeqCst) && calls.finished.load(SeqCst) == 0 {
            wait_until("cancellation", || cancelled.load(SeqCst));
        }
        Ok(())
    });
    assert_eq!(
        format!("{:?}", fake.plan(&input, 1 << 24)),
        format!("{expected:?}")
    );
}

#[test]
fn a_call_that_fails_only_beside_others_is_made_again_alone() {
    let input = repository(12);
    let expected = Fake::new(1, |_, _, _, _| Ok(())).plan(&input, 1 << 20);
    let fake = Fake::new(4, |path, before, _, _| {
        if path == "dir1/f04.txt" && before == 0 {
            return Err(invalid("deadline"));
        }
        Ok(())
    });
    assert_eq!(
        format!("{:?}", fake.plan(&input, 1 << 20).unwrap()),
        format!("{:?}", expected.unwrap())
    );
}
