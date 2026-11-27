use alloc::boxed::Box;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering};
use no_std_tool::collections::BoundedQueue;
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Asynchronous control/reclaim messages sent to the background [`CacheDaemon`].
#[derive(Copy, Clone, Debug)]
pub enum DaemonMsg {
    TriggerReclaim,
    Shutdown,
}

/// Safe RAII background daemon that advances QSBR epochs and sweeps retired slab entries.
/// Dropping automatically signals shutdown and joins the worker thread.
pub struct CacheDaemon {
    running: Arc<AtomicBool>,
    tx: Arc<BoundedQueue<DaemonMsg, 4096>>,
    handle: Option<JoinHandle<()>>,
}

impl CacheDaemon {
    /// Spawns a background daemon driven by the provided reclaim callback.
    pub fn spawn<F>(mut on_tick: F) -> Self
    where
        F: FnMut() + Send + 'static,
    {
        let running = Arc::new(AtomicBool::new(true));
        let tx: Arc<BoundedQueue<DaemonMsg, 4096>> = Arc::from(BoundedQueue::new_boxed());
        let running_bg = Arc::clone(&running);
        let rx_bg = Arc::clone(&tx);

        let handle = thread::spawn(move || {
            while running_bg.load(Ordering::Acquire) {
                let mut saw_shutdown = false;
                let mut processed = 0usize;
                while processed < 64 {
                    match rx_bg.pop() {
                        Some(DaemonMsg::Shutdown) => {
                            saw_shutdown = true;
                            break;
                        }
                        Some(DaemonMsg::TriggerReclaim) => {
                            processed += 1;
                        }
                        None => break,
                    }
                }
                if saw_shutdown || !running_bg.load(Ordering::Acquire) {
                    break;
                }
                on_tick();
                if processed == 0 {
                    thread::sleep(Duration::from_micros(250));
                }
            }
            on_tick();
        });

        Self {
            running,
            tx,
            handle: Some(handle),
        }
    }

    /// Requests an asynchronous reclaim cycle in the background worker without blocking.
    #[inline]
    pub fn notify_reclaim(&self) {
        let _ = self.tx.push(DaemonMsg::TriggerReclaim);
    }

    /// Explicitly stops and joins the background worker thread.
    pub fn stop(&mut self) {
        self.running.store(false, Ordering::Release);
        let _ = self.tx.push(DaemonMsg::Shutdown);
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

/// Boxed message queue capacity note: kept power-of-two (`4096`) for wait-free masking.
pub fn _boxed_queue_for_docs() -> Box<BoundedQueue<DaemonMsg, 4096>> {
    BoundedQueue::new_boxed()
}
