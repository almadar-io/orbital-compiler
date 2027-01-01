//! One way for a phase to spread a long list over the machine's cores.

use std::sync::atomic::{AtomicUsize, Ordering};

/// A list shorter than this is worked through by the caller's own thread.
const LARGE: usize = 256;

/// `run` over `work`, `size` items at a time, on a thread per core for a large list. Each thread begins with its own
/// `start` and takes the next items that are free; the answers stand in the order of the work.
pub(crate) fn on_workers<T: Sync, S, A: Send>(
    work: &[T],
    size: usize,
    start: impl Fn() -> S + Sync,
    run: impl Fn(&mut S, &[T]) -> A + Sync,
) -> Vec<A> {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    spread(work, size, if work.len() < LARGE { 1 } else { cores }, start, run)
}

fn spread<T: Sync, S, A: Send>(
    work: &[T],
    size: usize,
    threads: usize,
    start: impl Fn() -> S + Sync,
    run: impl Fn(&mut S, &[T]) -> A + Sync,
) -> Vec<A> {
    let parts: Vec<&[T]> = work.chunks(size).collect();
    if threads.min(parts.len()) < 2 {
        let mut state = start();
        return parts.into_iter().map(|part| run(&mut state, part)).collect();
    }
    let next = AtomicUsize::new(0);
    let take = || {
        let mut state = start();
        let mut answers = Vec::new();
        loop {
            let at = next.fetch_add(1, Ordering::Relaxed);
            let Some(part) = parts.get(at) else {
                return answers;
            };
            answers.push((at, run(&mut state, part)));
        }
    };
    let mut answers: Vec<(usize, A)> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..threads.min(parts.len()))
            .map(|_| std::thread::Builder::new().stack_size(64 * 1024 * 1024).spawn_scoped(scope, take).expect("a worker thread starts"))
            .collect();
        handles.into_iter().flat_map(|h| h.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))).collect()
    });
    answers.sort_by_key(|(at, _)| *at);
    answers.into_iter().map(|(_, answer)| answer).collect()
}

#[cfg(test)]
mod tests {
    use super::spread;

    #[test]
    fn the_answers_stand_in_the_order_of_the_work_on_any_number_of_threads() {
        let work: Vec<usize> = (0..1000).collect();
        let alone = spread(&work, 7, 1, || 0usize, |_, part| part.iter().map(|n| n * 2).collect::<Vec<_>>());
        for threads in [2, 3, 16, 400] {
            let spread_out = spread(&work, 7, threads, || 0usize, |_, part| part.iter().map(|n| n * 2).collect::<Vec<_>>());
            assert_eq!(spread_out, alone, "{threads} threads");
        }
        assert_eq!(alone.concat(), work.iter().map(|n| n * 2).collect::<Vec<_>>());
    }

    #[test]
    fn a_thread_keeps_its_own_state_from_part_to_part() {
        let work = vec![1usize; 600];
        let seen = spread(&work, 1, 4, || 0usize, |count, part| {
            *count += part.len();
            *count
        });
        assert_eq!(seen.iter().filter(|count| **count == 1).count() <= 4, true, "one first part a thread at most");
        assert_eq!(seen.len(), 600);
    }

    #[test]
    fn an_empty_list_answers_nothing() {
        assert!(spread(&[] as &[u8], 4, 8, || (), |_, part| part.len()).is_empty());
    }
}
