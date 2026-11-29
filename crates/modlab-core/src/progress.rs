//! A generic "how far along" callback for long file work (unpacking an
//! archive, copying a mod tree). The Core and the game adapters report in
//! bytes: a file count would stall on one huge file, while bytes move on
//! every chunk. The client decides what to do with it (the Tauri host turns
//! it into a throttled event); nothing here knows about a window.

use std::cell::Cell;

/// `(done, total)` in bytes. Called with a growing `done`; the last call has
/// `done == total`. `total` may be 0 (nothing to do) and is then called once.
pub type ProgressFn<'a> = dyn Fn(u64, u64) + 'a;

/// How many reports one job makes at most while it runs (plus the last).
const STEPS: u64 = 200;

/// Counts bytes and calls the callback at most about [`STEPS`] times, so a
/// slow consumer is not woken for every 8 KiB chunk.
pub struct Tally<'a> {
    progress: Option<&'a ProgressFn<'a>>,
    total: u64,
    step: u64,
    done: Cell<u64>,
    last_reported: Cell<u64>,
}

impl<'a> Tally<'a> {
    #[must_use]
    pub fn new(total: u64, progress: Option<&'a ProgressFn<'a>>) -> Self {
        Self {
            progress,
            total,
            step: (total / STEPS).max(1),
            done: Cell::new(0),
            last_reported: Cell::new(0),
        }
    }

    /// Record `bytes` more done. Never reports past `total`.
    pub fn add(&self, bytes: u64) {
        let done = (self.done.get() + bytes).min(self.total);
        self.done.set(done);
        if done < self.total && done - self.last_reported.get() >= self.step {
            self.last_reported.set(done);
            if let Some(progress) = self.progress {
                progress(done, self.total);
            }
        }
    }

    /// Report the end: `done == total`, once.
    pub fn finish(&self) {
        self.done.set(self.total);
        self.last_reported.set(self.total);
        if let Some(progress) = self.progress {
            progress(self.total, self.total);
        }
    }
}

/// A reader that counts what passes through it.
pub struct CountingReader<'r, 't> {
    inner: &'r mut dyn std::io::Read,
    tally: &'r Tally<'t>,
}

impl<'r, 't> CountingReader<'r, 't> {
    pub fn new(inner: &'r mut dyn std::io::Read, tally: &'r Tally<'t>) -> Self {
        Self { inner, tally }
    }
}

impl std::io::Read for CountingReader<'_, '_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.tally.add(n as u64);
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn reports_grow_and_end_at_total_once() {
        let seen = RefCell::new(Vec::new());
        let cb = |d: u64, t: u64| seen.borrow_mut().push((d, t));
        let tally = Tally::new(1_000, Some(&cb));
        for _ in 0..100 {
            tally.add(10);
        }
        tally.finish();
        let seen = seen.borrow();
        assert_eq!(seen.last(), Some(&(1_000, 1_000)));
        assert_eq!(seen.iter().filter(|(d, _)| *d == 1_000).count(), 1);
        assert!(seen.windows(2).all(|w| w[0].0 < w[1].0));
    }

    #[test]
    fn an_empty_job_still_reports_the_end() {
        let seen = RefCell::new(Vec::new());
        let cb = |d: u64, t: u64| seen.borrow_mut().push((d, t));
        let tally = Tally::new(0, Some(&cb));
        tally.finish();
        assert_eq!(*seen.borrow(), vec![(0, 0)]);
    }
}
