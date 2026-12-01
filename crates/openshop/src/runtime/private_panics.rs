//! Code of the application that handles credentials, run so that what a panic
//! in it says is written nowhere: the message can quote a secret, and the
//! panic hooks of the process print it or report it.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::future::poll_fn;
use std::panic::{self, AssertUnwindSafe};
use std::pin::pin;
use std::sync::Once;

use futures::FutureExt;

thread_local! {
    /// Whether what this thread is running keeps its panics private.
    static PRIVATE: Cell<bool> = const { Cell::new(false) };
    /// Where the last private panic of this thread happened.
    static PLACE: RefCell<Option<String>> = const { RefCell::new(None) };
}

static HOOK: Once = Once::new();

/// Whether this thread is running code whose panics are private.
#[cfg_attr(not(feature = "sentry"), allow(dead_code))]
pub(crate) fn is_private() -> bool {
    PRIVATE.try_with(Cell::get).unwrap_or(false)
}

/// Puts a hook before the ones of the process, which are not called for a
/// private panic.
fn install_hook() {
    // The hooks cannot be changed while the thread unwinds.
    if std::thread::panicking() {
        return;
    }
    HOOK.call_once(|| {
        let next = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            if !is_private() {
                return next(info);
            }
            let place = info.location().map(ToString::to_string);
            if cfg!(panic = "abort") {
                // Nothing catches it: this is all that is ever said of it.
                use std::io::Write;
                let place = place.as_deref().unwrap_or("an unknown place");
                let _ = writeln!(std::io::stderr(), "[openshop] A provider panicked at {place}");
                return;
            }
            let _ = PLACE.try_with(|kept| kept.replace(place));
        }));
    });
}

/// Keeps the panics of this thread private for as long as it is kept.
struct Private {
    outer: bool,
}

impl Private {
    fn enter() -> Self {
        Self {
            outer: PRIVATE.replace(true),
        }
    }
}

impl Drop for Private {
    fn drop(&mut self) {
        PRIVATE.set(self.outer);
    }
}

/// A private panic that was caught: where it happened, never its message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PrivatePanic {
    pub(crate) place: Option<String>,
}

impl PrivatePanic {
    fn caught(_payload: Box<dyn Any + Send>) -> Self {
        Self { place: PLACE.take() }
    }
}

/// Runs `work`, the call that makes the future included.
pub(crate) async fn run<F: Future>(work: impl FnOnce() -> F) -> Result<F::Output, PrivatePanic> {
    install_hook();
    let mut work = pin!(AssertUnwindSafe(async { work().await }).catch_unwind());
    poll_fn(|context| {
        // The future can move to another thread between two polls.
        let _private = Private::enter();
        work.as_mut().poll(context).map_err(PrivatePanic::caught)
    })
    .await
}

/// Runs `work`, which does not wait.
pub(crate) fn run_sync<T>(work: impl FnOnce() -> T) -> Result<T, PrivatePanic> {
    install_hook();
    let _private = Private::enter();
    panic::catch_unwind(AssertUnwindSafe(work)).map_err(PrivatePanic::caught)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_private_panic_is_caught_with_its_place_alone() {
        let caught = run(|| async {
            tokio::task::yield_now().await;
            panic!("token=secret")
        });
        let caught: PrivatePanic = caught.await.map(|(): ()| ()).unwrap_err();
        assert!(
            caught.place.as_deref().unwrap().contains("private_panics.rs"),
            "{caught:?}"
        );
        assert!(!format!("{caught:?}").contains("secret"));
        assert!(!is_private());

        assert!(run_sync(|| -> () { panic!("token=secret") }).is_err());
        assert!(!is_private());
        assert_eq!(run(|| async { is_private() }).await, Ok(true));
    }
}
