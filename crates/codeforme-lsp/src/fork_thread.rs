//! A thread that starts child processes on behalf of async code.
//!
//! A child started with `PR_SET_PDEATHSIG` is killed when the *thread* that forked it ends,
//! not when the process does. A tokio worker is no safe parent: `block_in_place` hands the
//! worker's core to a new thread and the old one becomes an idle blocking-pool thread, which
//! the runtime retires after its keep-alive, and every child it forked dies with it.
//! [`ForkThread`] is the parent that is safe: one named thread, started on first use, that
//! lives exactly as long as the value that owns it.

use std::any::Any;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Mutex;
use std::sync::mpsc;
use tokio::runtime::Handle;

type Job = Box<dyn FnOnce() + Send>;

/// Runs closures one after the other on a thread of its own. The thread ends when the
/// `ForkThread` is dropped (after the closure it is running), and whatever it forked with
/// `PR_SET_PDEATHSIG` is killed then: that is how a child dies with its owner. Make it
/// live as long as the children are wanted, and keep the closures short (a fork, not a wait).
pub struct ForkThread {
    name: &'static str,
    jobs: Mutex<Option<mpsc::Sender<Job>>>,
}

impl ForkThread {
    /// `name` is the name of the thread, once it is started.
    pub const fn new(name: &'static str) -> ForkThread {
        ForkThread {
            name,
            jobs: Mutex::new(None),
        }
    }

    /// Queue `job`, starting the thread if it is not running (or has died).
    fn submit(&self, job: Job) -> io::Result<()> {
        let mut jobs = self.jobs.lock().unwrap();
        if let Some(tx) = jobs.as_ref() {
            match tx.send(job) {
                Ok(()) => return Ok(()),
                // the thread is gone; a new one takes this job
                Err(mpsc::SendError(back)) => return self.restart(&mut jobs, back),
            }
        }
        self.restart(&mut jobs, job)
    }

    fn restart(&self, jobs: &mut Option<mpsc::Sender<Job>>, job: Job) -> io::Result<()> {
        let (tx, rx) = mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name(self.name.to_string())
            .spawn(move || rx.into_iter().for_each(|job| job()))?;
        tx.send(job)
            .map_err(|_| io::Error::other(format!("the {} thread ended at once", self.name)))?;
        *jobs = Some(tx);
        Ok(())
    }

    /// The closure wrapped to run with the caller's runtime entered (a tokio process needs
    /// one to register itself), reporting a panic as an error instead of ending the thread.
    fn wrap<T: Send + 'static>(
        &self,
        f: impl FnOnce() -> T + Send + 'static,
        reply: impl FnOnce(io::Result<T>) + Send + 'static,
    ) -> Job {
        let handle = Handle::try_current().ok();
        let name = self.name;
        Box::new(move || {
            let _entered = handle.as_ref().map(Handle::enter);
            let result = catch_unwind(AssertUnwindSafe(f)).map_err(|p| panicked(name, p));
            reply(result);
        })
    }

    /// Run `f` on the thread and wait for it without blocking the caller's thread.
    pub async fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> io::Result<T> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.submit(self.wrap(f, move |r| {
            let _ = tx.send(r);
        }))?;
        rx.await
            .map_err(|_| io::Error::other(format!("the {} thread ended", self.name)))?
    }

    /// Run `f` on the thread and wait for it, blocking this one: for the few milliseconds
    /// of a fork, from code that is not async itself.
    pub fn run_blocking<T: Send + 'static>(
        &self,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> io::Result<T> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.submit(self.wrap(f, move |r| {
            let _ = tx.send(r);
        }))?;
        rx.recv()
            .map_err(|_| io::Error::other(format!("the {} thread ended", self.name)))?
    }
}

fn panicked(name: &str, payload: Box<dyn Any + Send>) -> io::Error {
    let what = payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied())
        .unwrap_or("no message");
    io::Error::other(format!("a job of the {name} thread panicked: {what}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jobs_run_in_order_on_one_named_thread_and_a_panic_is_an_error() {
        let t = ForkThread::new("test-fork-thread");
        let name = |_: ()| std::thread::current().name().map(str::to_string);
        let a = t.run_blocking(move || name(())).unwrap();
        let b = t.run_blocking(move || name(())).unwrap();
        assert_eq!(a.as_deref(), Some("test-fork-thread"));
        assert_eq!(a, b);
        let err = t.run_blocking(|| panic!("boom")).unwrap_err();
        assert!(err.to_string().contains("boom"), "{err}");
        // it carries on
        assert_eq!(t.run_blocking(|| 7).unwrap(), 7);
    }

    #[tokio::test]
    async fn the_caller_runtime_is_entered() {
        let t = ForkThread::new("test-fork-thread");
        let ok = t.run(|| Handle::try_current().is_ok()).await.unwrap();
        assert!(ok);
    }
}
