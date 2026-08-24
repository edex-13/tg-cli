//! Worker-pool `map` used wherever the tool fans out over repos or directories.
//!
//! A queue rather than fixed chunks on purpose: chunking makes every batch wait for
//! its slowest member, so one slow item stalls a group of otherwise idle workers.

/// Apply `f` to every item across `workers` threads, returning results in input order.
pub fn map<T, R, F>(items: &[T], workers: usize, f: F) -> Vec<R>
where
    T: Sync,
    R: Send,
    F: Fn(&T) -> R + Send + Sync,
{
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    if items.is_empty() {
        return Vec::new();
    }
    let workers = workers.clamp(1, items.len());
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<(usize, R)>> = Mutex::new(Vec::with_capacity(items.len()));

    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= items.len() {
                    break;
                }
                let value = f(&items[i]);
                results.lock().expect("worker pool mutex").push((i, value));
            });
        }
    });

    let mut out = results.into_inner().expect("worker pool mutex");
    out.sort_by_key(|(i, _)| *i);
    out.into_iter().map(|(_, v)| v).collect()
}

/// Sensible worker count for I/O-bound local work (file deletion, git subprocesses):
/// oversubscribe the CPUs, since threads spend their time waiting.
pub fn io_workers() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get() * 2)
        .unwrap_or(8)
        .clamp(4, 32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_input_order() {
        let items: Vec<usize> = (0..50).collect();
        let doubled = map(&items, 8, |n| n * 2);
        assert_eq!(doubled, items.iter().map(|n| n * 2).collect::<Vec<_>>());
    }

    #[test]
    fn handles_empty_and_single() {
        let empty: Vec<u8> = Vec::new();
        assert!(map(&empty, 8, |n| *n).is_empty());
        assert_eq!(map(&[7u8], 8, |n| *n), vec![7]);
    }

    #[test]
    fn runs_every_item_exactly_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let items: Vec<usize> = (0..200).collect();
        let calls = AtomicUsize::new(0);
        let out = map(&items, 16, |_| {
            calls.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(out.len(), 200);
        assert_eq!(calls.load(Ordering::Relaxed), 200);
    }
}
