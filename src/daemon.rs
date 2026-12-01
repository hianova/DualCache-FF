use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::time::Duration;
use std::thread::{self, JoinHandle, Thread};
use std::time::Instant;

/// Lock-free, event-driven background daemon (`thread::park` / `thread::park_timeout` /
/// `unpark`) that advances QSBR epochs and sweeps retired slab entries or timer-wheel
/// deadlines only when notified or at an armed deadline.
///
/// Consumes **0 idle wakeups/sec** when idle (`None` -> `thread::park()`) and cleanly joins on
/// `Drop`.
pub struct CacheDaemon {
    running: Arc<AtomicBool>,
    pending: Arc<AtomicBool>,
    wakeups: Arc<AtomicU64>,
    deadline_epoch_ns: Arc<AtomicU64>,
    epoch_start: Instant,
    worker_thread: Thread,
    handle: Option<JoinHandle<()>>,
}

#[inline]
fn min_opt_duration(a: Option<Duration>, b: Option<Duration>) -> Option<Duration> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

#[inline]
fn elapsed_ns_nonzero(epoch_start: Instant) -> u64 {
    let ns = epoch_start.elapsed().as_nanos();
    let clamped = ns.min(u64::MAX as u128) as u64;
    clamped.max(1)
}

impl CacheDaemon {
    /// Spawns a parked background daemon sharing `pending` with callers.
    pub fn spawn<F>(pending: Arc<AtomicBool>, on_tick: F) -> Self
    where
        F: FnMut() + Send + 'static,
    {
        Self::spawn_with_timeout(pending, on_tick, || None)
    }

    /// Spawns a parked background daemon sharing `pending` and an external `wakeups` counter.
    pub fn spawn_with_wakeups<F>(
        pending: Arc<AtomicBool>,
        wakeups: Arc<AtomicU64>,
        on_tick: F,
    ) -> Self
    where
        F: FnMut() + Send + 'static,
    {
        Self::spawn_with_timeout_and_wakeups(pending, wakeups, on_tick, || None)
    }

    /// Spawns a parked background daemon with optional deadline-aware parking (`park_timeout`).
    ///
    /// - When `pending` is set, runs `on_tick()` immediately.
    /// - Otherwise queries `next_timeout()` (and any armed [`Self::unpark_after`] deadline):
    ///   - `None` parks indefinitely via [`thread::park`] (`0.0` idle wakeups/sec).
    ///   - `Some(dur)` parks via [`thread::park_timeout`] and triggers `on_tick()` when the
    ///     deadline expires or `pending` is signaled.
    pub fn spawn_with_timeout<F, D>(
        pending: Arc<AtomicBool>,
        on_tick: F,
        next_timeout: D,
    ) -> Self
    where
        F: FnMut() + Send + 'static,
        D: FnMut() -> Option<Duration> + Send + 'static,
    {
        Self::spawn_with_timeout_and_wakeups(pending, Arc::new(AtomicU64::new(0)), on_tick, next_timeout)
    }

    fn spawn_with_timeout_and_wakeups<F, D>(
        pending: Arc<AtomicBool>,
        wakeups: Arc<AtomicU64>,
        mut on_tick: F,
        mut next_timeout: D,
    ) -> Self
    where
        F: FnMut() + Send + 'static,
        D: FnMut() -> Option<Duration> + Send + 'static,
    {
        let running = Arc::new(AtomicBool::new(true));
        let deadline_epoch_ns = Arc::new(AtomicU64::new(0));
        let epoch_start = Instant::now();

        let running_bg = Arc::clone(&running);
        let pending_bg = Arc::clone(&pending);
        let wakeups_bg = Arc::clone(&wakeups);
        let deadline_bg = Arc::clone(&deadline_epoch_ns);

        let handle = thread::spawn(move || {
            while running_bg.load(Ordering::Acquire) {
                if pending_bg.swap(false, Ordering::AcqRel) {
                    on_tick();
                    wakeups_bg.fetch_add(1, Ordering::Release);
                    continue;
                }

                let atomic_target = deadline_bg.load(Ordering::Acquire);
                let atomic_timeout = if atomic_target == 0 {
                    None
                } else {
                    let now_ns = elapsed_ns_nonzero(epoch_start);
                    if now_ns >= atomic_target {
                        let _ = deadline_bg.compare_exchange(
                            atomic_target,
                            0,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        );
                        Some(Duration::ZERO)
                    } else {
                        Some(Duration::from_nanos(atomic_target - now_ns))
                    }
                };

                let timeout = min_opt_duration(next_timeout(), atomic_timeout);
                match timeout {
                    None => thread::park(),
                    Some(dur) if dur.is_zero() => {
                        on_tick();
                        wakeups_bg.fetch_add(1, Ordering::Release);
                    }
                    Some(dur) => {
                        let wait_start = Instant::now();
                        thread::park_timeout(dur);
                        if !running_bg.load(Ordering::Acquire) {
                            break;
                        }
                        if pending_bg.swap(false, Ordering::AcqRel) {
                            on_tick();
                            wakeups_bg.fetch_add(1, Ordering::Release);
                            continue;
                        }
                        let atomic_expired = if atomic_target != 0
                            && elapsed_ns_nonzero(epoch_start) >= atomic_target
                        {
                            let _ = deadline_bg.compare_exchange(
                                atomic_target,
                                0,
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            );
                            true
                        } else {
                            false
                        };
                        if wait_start.elapsed() >= dur
                            || atomic_expired
                            || next_timeout().is_some_and(|d| d.is_zero())
                        {
                            on_tick();
                            wakeups_bg.fetch_add(1, Ordering::Release);
                        }
                    }
                }
            }
            if pending_bg.swap(false, Ordering::AcqRel) {
                on_tick();
            }
        });
        let worker_thread = handle.thread().clone();

        Self {
            running,
            pending,
            wakeups,
            deadline_epoch_ns,
            epoch_start,
            worker_thread,
            handle: Some(handle),
        }
    }

    /// Coalesced lock-free wakeup signaling a reclaim pass without blocking writers.
    #[inline]
    pub fn notify_reclaim(&self) {
        if !self.pending.swap(true, Ordering::AcqRel) {
            self.worker_thread.unpark();
        }
    }

    /// Unparks the background worker directly when caller already flipped `pending`.
    #[inline]
    pub fn unpark(&self) {
        self.worker_thread.unpark();
    }

    /// Returns a handle to the underlying daemon [`Thread`] for lock-free unparking.
    #[inline]
    pub fn thread(&self) -> &Thread {
        &self.worker_thread
    }

    /// Arms or clears an optional deadline after which the daemon wakes to run `on_tick`.
    ///
    /// Passing `None` disarms the atomic deadline (preserving 0.0 wakeups/sec when idle).
    #[inline]
    pub fn unpark_after(&self, delay: Option<Duration>) {
        match delay {
            None => {
                self.deadline_epoch_ns.store(0, Ordering::Release);
            }
            Some(d) => {
                let target = self
                    .epoch_start
                    .elapsed()
                    .as_nanos()
                    .saturating_add(d.as_nanos())
                    .clamp(1, u64::MAX as u128) as u64;
                self.deadline_epoch_ns.store(target, Ordering::Release);
                self.worker_thread.unpark();
            }
        }
    }

    /// Total wakeup ticks executed by this daemon (0 while idle).
    #[inline]
    pub fn wakeups(&self) -> u64 {
        self.wakeups.load(Ordering::Acquire)
    }

    /// Explicitly signals shutdown, unparks, and joins the daemon thread cleanly.
    pub fn stop(&mut self) {
        self.running.store(false, Ordering::Release);
        self.worker_thread.unpark();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for CacheDaemon {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(all(test, not(miri)))]
mod tests {
    use super::CacheDaemon;
    use alloc::sync::Arc;
    use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use core::time::Duration;
    use std::thread;

    #[test]
    fn daemon_idle_zero_wakeups_and_deadline_wakeup() {
        let pending = Arc::new(AtomicBool::new(false));
        let ticks = Arc::new(AtomicU64::new(0));
        let armed_ns = Arc::new(AtomicU64::new(0));

        let ticks_cb = Arc::clone(&ticks);
        let armed_cb = Arc::clone(&armed_ns);
        let armed_clear = Arc::clone(&armed_ns);

        let mut daemon = CacheDaemon::spawn_with_timeout(
            Arc::clone(&pending),
            move || {
                ticks_cb.fetch_add(1, Ordering::Relaxed);
                armed_clear.store(0, Ordering::Release);
            },
            move || {
                let ns = armed_cb.load(Ordering::Acquire);
                if ns == 0 {
                    None
                } else {
                    Some(Duration::from_nanos(ns))
                }
            },
        );

        thread::sleep(Duration::from_millis(60));
        assert_eq!(daemon.wakeups(), 0);
        assert_eq!(ticks.load(Ordering::Relaxed), 0);

        // Arm a 10ms deadline via callback and wake daemon so it switches to park_timeout.
        armed_ns.store(10_000_000, Ordering::Release);
        daemon.unpark();
        thread::sleep(Duration::from_millis(60));
        assert_eq!(daemon.wakeups(), 1);
        assert_eq!(ticks.load(Ordering::Relaxed), 1);

        // Returns to 0 wakeups/sec when idle again.
        thread::sleep(Duration::from_millis(50));
        assert_eq!(daemon.wakeups(), 1);

        // Arm via unpark_after(Some(10ms)).
        daemon.unpark_after(Some(Duration::from_millis(10)));
        thread::sleep(Duration::from_millis(60));
        assert_eq!(daemon.wakeups(), 2);
        assert_eq!(ticks.load(Ordering::Relaxed), 2);

        daemon.unpark_after(None);
        daemon.stop();
    }
}
