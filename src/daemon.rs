use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle, Thread};

/// Lock-free, event-driven background daemon (`thread::park` / `unpark`) that advances QSBR
/// epochs and sweeps retired slab entries only when notified by write batches.
///
/// Consumes **0 idle wakeups/sec** when idle and cleanly joins on `Drop`.
pub struct CacheDaemon {
    running: Arc<AtomicBool>,
    pending: Arc<AtomicBool>,
    wakeups: Arc<AtomicU64>,
    worker_thread: Thread,
    handle: Option<JoinHandle<()>>,
}

impl CacheDaemon {
    /// Spawns a parked background daemon sharing `pending` with callers.
    pub fn spawn<F>(pending: Arc<AtomicBool>, mut on_tick: F) -> Self
    where
        F: FnMut() + Send + 'static,
    {
        let running = Arc::new(AtomicBool::new(true));
        let wakeups = Arc::new(AtomicU64::new(0));
        let running_bg = Arc::clone(&running);
        let pending_bg = Arc::clone(&pending);
        let wakeups_bg = Arc::clone(&wakeups);

        let handle = thread::spawn(move || {
            while running_bg.load(Ordering::Acquire) {
                if pending_bg.swap(false, Ordering::AcqRel) {
                    wakeups_bg.fetch_add(1, Ordering::Relaxed);
                    on_tick();
                    continue;
                }
                thread::park();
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

    /// Total wakeup ticks executed by this daemon (0 while idle).
    #[inline]
    pub fn wakeups(&self) -> u64 {
        self.wakeups.load(Ordering::Relaxed)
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
