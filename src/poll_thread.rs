use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use log::trace;

use crate::NrgyResult;

/// For types that manage their own internal synchronisation (e.g. `TeslaVehicle`).
/// `PollThread` holds an `Arc<T>` and calls through `&self`.
pub trait Pollable: Send + Sync + 'static {
    fn name(&self) -> &'static str;
    fn init(&self) -> NrgyResult<()>;
    fn poll(&self);
    fn default_interval(&self) -> Duration;
}

/// For types that require exclusive access on each call (e.g. `SolarEdge`).
/// Wrap in `Arc<Mutex<T>>` to obtain a `Pollable`.
pub trait PollableMut: Send + 'static {
    fn name(&self) -> &'static str;
    fn init(&mut self) -> NrgyResult<()>;
    fn poll(&mut self);
    fn default_interval(&self) -> Duration;
}

impl<T: PollableMut + Send> Pollable for Mutex<T> {
    fn name(&self) -> &'static str {
        self.lock().unwrap().name()
    }
    fn init(&self) -> NrgyResult<()> {
        self.lock().unwrap().init()
    }
    fn poll(&self) {
        self.lock().unwrap().poll()
    }
    fn default_interval(&self) -> Duration {
        self.lock().unwrap().default_interval()
    }
}

pub struct PollThread {
    poll_interval_nanos: Arc<AtomicU64>,
    handle: JoinHandle<()>,
}

impl PollThread {
    pub fn start<T: Pollable>(task: Arc<T>) -> NrgyResult<Self> {
        let (default_interval, name) = (task.default_interval(), task.name());
        task.init()?;

        let poll_interval_nanos =
            Arc::new(AtomicU64::new(default_interval.as_nanos() as u64));
        let thread_task = task.clone();
        let thread_interval = poll_interval_nanos.clone();

        let handle = thread::spawn(move || {
            let interval = || thread_interval.load(Ordering::Relaxed) as u64;

            let mut last = Instant::now();
            while interval() > 0 {
                let elapsed = || last.elapsed().as_nanos() as u64;

                let to_wait = interval().saturating_sub(elapsed());
                if to_wait > 0 {
                    thread::park_timeout(Duration::from_nanos(to_wait));
                }

                let nanos = interval();
                if nanos > 0 && elapsed() >= nanos {
                    trace!("Polling {name}");
                    thread_task.poll();
                    last = Instant::now();
                }
            }
        });

        Ok(Self {
            poll_interval_nanos,
            handle,
        })
    }

    pub fn set_interval(&self, interval: Duration) {
        let nanos = interval.as_nanos() as u64;
        self.poll_interval_nanos.swap(nanos, Ordering::Relaxed);
        // Unpark the thread only if the interval changed.
        if nanos != interval.as_nanos() as u64 {
            self.handle.thread().unpark();
        }
    }
}

impl Drop for PollThread {
    fn drop(&mut self) {
        self.set_interval(Duration::from_nanos(0));
    }
}
