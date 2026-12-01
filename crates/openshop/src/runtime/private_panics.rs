//! Code of the application that handles credentials, run so that what a panic
//! in it says is written nowhere: the message can quote a secret, and the
//! panic hooks of the process print it or report it.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::future::poll_fn;
use std::panic::{self, AssertUnwindSafe};
use std::pin::Pin;
use std::sync::Once;

use futures::FutureExt;
use serde_json::json;

use crate::runtime::logger;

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
    /// Called while the panics of the thread are private: the payload is a
    /// value of the application, whose destructor can panic too.
    fn caught(payload: Box<dyn Any + Send>) -> Self {
        let place = PLACE.try_with(RefCell::take).ok().flatten();
        if let Err(payload) = panic::catch_unwind(AssertUnwindSafe(|| drop(payload))) {
            // No end to it otherwise: a payload that panics with another one.
            Box::leak(payload);
            let _ = PLACE.try_with(RefCell::take);
        }
        Self { place }
    }
}

/// A future whose destructors are run as its polls are, when it is given up
/// before its end too.
struct Guarded<F> {
    future: Option<Pin<Box<F>>>,
}

impl<F> Drop for Guarded<F> {
    fn drop(&mut self) {
        let future = self.future.take();
        let Err(panic) = run_sync(|| drop(future)) else {
            return;
        };
        // Nobody waits for the future anymore: a line of log is all there is.
        if !std::thread::panicking() {
            let mut details = json!({ "category": "panic" });
            if let Some(place) = panic.place {
                details["at"] = json!(place);
            }
            logger::error_with("[openshop] A provider panicked while it was given up", details);
        }
    }
}

/// Runs `work`, the call that makes the future and the drop of it included.
pub(crate) async fn run<F: Future>(work: impl FnOnce() -> F) -> Result<F::Output, PrivatePanic> {
    install_hook();
    let mut work = Guarded {
        future: Some(Box::pin(AssertUnwindSafe(async { work().await }).catch_unwind())),
    };
    poll_fn(|context| {
        // The future can move to another thread between two polls.
        let _private = Private::enter();
        let future = work.future.as_mut().expect("taken by its drop alone");
        future.as_mut().poll(context).map_err(PrivatePanic::caught)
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
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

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

    /// Panics with a secret when it is dropped, and says whether that was private.
    struct Bomb(Arc<Mutex<Vec<bool>>>);

    impl Drop for Bomb {
        fn drop(&mut self) {
            self.0.lock().unwrap().push(is_private());
            panic!("token=secret");
        }
    }

    #[tokio::test]
    async fn the_panic_of_a_drop_is_private_when_the_future_is_given_up() {
        let drops = Arc::default();
        let work = async |drops: &Arc<Mutex<Vec<bool>>>| {
            let _bomb = Bomb(drops.clone());
            std::future::pending::<()>().await;
        };

        // Canceled.
        let mut canceled = Box::pin(run(|| work(&drops)));
        assert!((&mut canceled).now_or_never().is_none());
        drop(canceled);
        assert_eq!(*drops.lock().unwrap(), [true]);

        // Out of time.
        let timed_out = tokio::time::timeout(Duration::from_millis(1), run(|| work(&drops)));
        assert!(timed_out.await.is_err());
        assert_eq!(*drops.lock().unwrap(), [true, true]);

        // While the thread unwinds already.
        let mut unwound = Box::pin(run(|| work(&drops)));
        assert!((&mut unwound).now_or_never().is_none());
        let caught = run_sync(|| {
            let _unwound = unwound;
            panic!("another one")
        });
        assert!(caught.is_err());
        assert_eq!(*drops.lock().unwrap(), [true, true, true]);
        assert!(!is_private());
    }

    #[tokio::test]
    async fn the_payload_of_a_private_panic_is_dropped_privately() {
        let drops = Arc::default();
        let bomb = Bomb(Arc::clone(&drops));
        let caught = run(|| async { panic::panic_any(bomb) }).await;
        let caught = caught.map(|(): ()| ()).unwrap_err();
        assert!(caught.place.is_some());
        assert_eq!(*drops.lock().unwrap(), [true]);
        assert!(!is_private());
    }
}
