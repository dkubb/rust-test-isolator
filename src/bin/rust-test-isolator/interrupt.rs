//! Safe process-lifetime external-interruption dispatch.
//!
//! One process-lifetime signal-hook action prevents a signal from falling
//! into signal-hook's unrestored global disposition. An ordinary relay
//! translates `SIGINT` into the one live invocation's cancellation authority
//! or terminates with status 130 while no invocation is subscribed. The
//! async signal handler itself only wakes signal-hook's self-pipe.

#![expect(
    clippy::implicit_return,
    reason = "the signal boundary uses expression tails for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow dispatch from binary boundary through subscription"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; ref patterns forbid the alternative"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible dispatch uses `?` for readable exact propagation"
)]
#![expect(
    clippy::single_call_fn,
    reason = "each transition remains a named owner-local audit boundary"
)]

#[cfg(unix)]
extern crate alloc;

#[cfg(unix)]
use alloc::sync::{Arc, Weak};
use core::error;
use core::fmt;
#[cfg(unix)]
use rust_test_isolator::model::task::Diagnostic;
use rust_test_isolator::pipeline::{self, Report, Request};
use rust_test_isolator::process::Cancellation;
use std::path::Path;

#[cfg(unix)]
use core::panic::AssertUnwindSafe;
#[cfg(all(test, unix))]
use core::time::Duration;
#[cfg(unix)]
use signal_hook::consts::signal::SIGINT;
#[cfg(unix)]
use signal_hook::iterator::{Handle, Signals};
#[cfg(unix)]
use std::panic::{catch_unwind, resume_unwind};
#[cfg(unix)]
use std::process;
#[cfg(unix)]
use std::sync::{Mutex, MutexGuard, OnceLock, mpsc};
#[cfg(unix)]
use std::thread::{self, JoinHandle};

/// The conventional process status for an unhandled interrupt.
#[cfg(unix)]
const SIGINT_EXIT_CODE: i32 = 130;

/// Runs one CLI invocation under process-lifetime operating-system dispatch.
///
/// The ordinary [`pipeline::run`] and [`pipeline::run_cancellable`] entry
/// points remain signal-free. Only the thin CLI chooses this adapter.
///
/// # Errors
///
/// Returns the unchanged pipeline refusal, or a tooling refusal when this
/// platform cannot install the dispatcher or publish one exclusive subscriber.
#[inline]
#[expect(
    clippy::redundant_pub_crate,
    reason = "the binary-private sibling module is the sole CLI caller"
)]
pub(super) fn run(request: &Request, directory: &Path) -> Result<Report, pipeline::Error> {
    match with_ctrl_c(|cancellation| pipeline::run_cancellable(request, directory, cancellation)) {
        Ok(result) => result,
        Err(source) => Err(pipeline::Error::Tooling {
            detail: source.to_string(),
        }),
    }
}

/// One closed refusal from the process signal boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Error {
    /// Another invocation already owns the process subscriber.
    #[cfg(unix)]
    Active,
    /// Signal-hook could not create the async-safe signal source.
    #[cfg(unix)]
    Install {
        /// The bounded operating-system diagnosis.
        detail: Diagnostic,
    },
    /// The ordinary process-lifetime relay could not be started.
    #[cfg(unix)]
    Thread {
        /// The bounded operating-system diagnosis.
        detail: Diagnostic,
    },
    /// The subscriber identity changed before its affine owner cleared it.
    #[cfg(unix)]
    RegistryIdentity,
    /// The private exclusivity registry was poisoned.
    #[cfg(unix)]
    RegistryPoisoned,
    /// This platform has no reviewed process-lifetime signal adapter.
    #[cfg(not(unix))]
    Unsupported,
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            #[cfg(unix)]
            Self::Active => f.write_str("another invocation already owns the SIGINT subscriber"),
            #[cfg(unix)]
            Self::Install { detail } => {
                write!(
                    f,
                    "the process SIGINT dispatcher could not be installed: {detail}"
                )
            }
            #[cfg(unix)]
            Self::Thread { detail } => {
                write!(f, "the process SIGINT relay could not be started: {detail}")
            }
            #[cfg(unix)]
            Self::RegistryPoisoned => f.write_str("the SIGINT subscriber registry is poisoned"),
            #[cfg(unix)]
            Self::RegistryIdentity => {
                f.write_str("the SIGINT subscriber identity changed before finalization")
            }
            #[cfg(not(unix))]
            Self::Unsupported => {
                f.write_str("this platform has no reviewed process-lifetime SIGINT adapter")
            }
        }
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "this closed leaf refusal has no nested source or custom provider"
)]
impl error::Error for Error {}

/// Runs one operation while owning the exact process subscriber.
#[cfg(unix)]
fn with_ctrl_c<Output>(operation: impl FnOnce(&Cancellation) -> Output) -> Result<Output, Error> {
    with_ctrl_c_inner(|cancellation, _subscription| operation(cancellation))
}

/// Exposes test-only dispatch acknowledgements without widening production.
#[cfg(all(test, unix))]
fn with_ctrl_c_observed<Output>(
    operation: impl FnOnce(&Cancellation, &Subscription) -> Output,
) -> Result<Output, Error> {
    with_ctrl_c_inner(operation)
}

/// Runs one operation while retaining its affine subscriber through unwind.
#[cfg(unix)]
fn with_ctrl_c_inner<Output>(
    operation: impl FnOnce(&Cancellation, &Subscription) -> Output,
) -> Result<Output, Error> {
    let _dispatcher = dispatcher()?;
    let cancellation = Arc::new(Cancellation::new());
    let subscription = Subscription::publish(Arc::downgrade(&cancellation))?;
    let outcome = catch_unwind(AssertUnwindSafe(|| operation(&cancellation, &subscription)));
    let finalized = subscription.finish();
    match outcome {
        Ok(output) => {
            finalized?;
            Ok(output)
        }
        Err(payload) => {
            drop(finalized);
            resume_unwind(payload)
        }
    }
}

/// Refuses the signal-owning adapter on every unsupported platform.
#[cfg(not(unix))]
fn with_ctrl_c<Output>(_operation: impl FnOnce(&Cancellation) -> Output) -> Result<Output, Error> {
    Err(Error::Unsupported)
}

/// The process-lifetime signal source and relay.
#[cfg(unix)]
#[derive(Debug)]
struct Dispatcher {
    /// The retained close authority, intentionally never invoked.
    _handle: Handle,
    /// The retained ordinary relay, intentionally never joined.
    _relay: JoinHandle<()>,
}

/// The process-lifetime dispatcher installation result.
#[cfg(unix)]
static DISPATCHER: OnceLock<Result<Dispatcher, Error>> = OnceLock::new();

/// The unforgeable identity of one live subscriber.
#[cfg(unix)]
#[derive(Debug)]
struct SubscriberToken;

/// One exact live invocation subscriber.
#[cfg(unix)]
#[derive(Debug)]
struct Subscriber {
    /// The invocation authority without process-lifetime ownership.
    cancellation: Weak<Cancellation>,
    /// Notifies exact-source tests only after one occupied dispatch.
    #[cfg(test)]
    processed: mpsc::Sender<()>,
    /// The exact affine subscriber identity.
    token: Arc<SubscriberToken>,
}

#[cfg(unix)]
impl Subscriber {
    /// Retains one upgraded authority through an exact relay dispatch.
    fn delivery(&self) -> Option<SignalDelivery> {
        self.cancellation.upgrade().map(|authority| SignalDelivery {
            authority,
            #[cfg(test)]
            notify_processed: self.processed.clone(),
        })
    }
}

/// One upgraded invocation authority for an exact relay dispatch.
#[cfg(unix)]
#[derive(Debug)]
struct SignalDelivery {
    /// The live invocation cancellation authority.
    authority: Arc<Cancellation>,
    /// Acknowledges test deliveries only after cancellation is requested.
    #[cfg(test)]
    notify_processed: mpsc::Sender<()>,
}

#[cfg(unix)]
impl SignalDelivery {
    /// Requests interruption before publishing any test acknowledgement.
    fn interrupt(self) {
        self.authority.interrupt();
        #[cfg(test)]
        let _acknowledged = self.notify_processed.send(());
    }
}

/// The only scoped process state: one weak subscriber and identity.
#[cfg(unix)]
static SUBSCRIBER: Mutex<Option<Subscriber>> = Mutex::new(None);

/// One affine subscriber cleared before invocation output is projected.
#[cfg(unix)]
#[derive(Debug)]
struct Subscription {
    /// Observes each processed occupied dispatch in test builds only.
    #[cfg(test)]
    processed: mpsc::Receiver<()>,
    /// The identity still requiring cleanup, absent after explicit finish.
    token: Option<Arc<SubscriberToken>>,
}

#[cfg(unix)]
impl Subscription {
    /// Publishes one weak invocation authority under exclusive ownership.
    fn publish(cancellation: Weak<Cancellation>) -> Result<Self, Error> {
        let mut subscriber = subscriber()?;
        if subscriber.is_some() {
            return Err(Error::Active);
        }
        let token = Arc::new(SubscriberToken);
        #[cfg(test)]
        let (notify_processed, processed) = mpsc::channel();
        *subscriber = Some(Subscriber {
            cancellation,
            #[cfg(test)]
            processed: notify_processed,
            token: Arc::clone(&token),
        });
        drop(subscriber);
        Ok(Self {
            #[cfg(test)]
            processed,
            token: Some(token),
        })
    }

    /// Waits only as a hang guard for one already-delivered test signal.
    #[cfg(test)]
    fn wait_for_dispatch(&self) -> Result<(), mpsc::RecvTimeoutError> {
        self.processed.recv_timeout(Duration::from_secs(5))
    }

    /// Clears this exact identity and consumes its Drop obligation.
    fn finish(mut self) -> Result<(), Error> {
        let Some(token) = self.token.take() else {
            return Err(Error::RegistryIdentity);
        };
        clear_subscriber(&token)
    }
}

/// Borrows the one process-lifetime dispatcher, installing it once.
#[cfg(unix)]
fn dispatcher() -> Result<&'static Dispatcher, Error> {
    DISPATCHER
        .get_or_init(install_dispatcher)
        .as_ref()
        .map_err(Clone::clone)
}

/// Installs the permanent signal action and ordinary relay.
#[cfg(unix)]
fn install_dispatcher() -> Result<Dispatcher, Error> {
    let (publish_signals, receive_signals) = mpsc::sync_channel(0);
    let relay = thread::Builder::new()
        .name("rust-test-isolator-sigint".to_owned())
        .spawn(move || {
            if let Ok(mut signals) = receive_signals.recv() {
                signal_relay(&mut signals);
            }
        })
        .map_err(|source| Error::Thread {
            detail: Diagnostic::bounded(&source.to_string()),
        })?;
    let signals = match Signals::new([SIGINT]) {
        Ok(signals) => signals,
        Err(source) => {
            drop(publish_signals);
            let _joined = relay.join();
            return Err(Error::Install {
                detail: Diagnostic::bounded(&source.to_string()),
            });
        }
    };
    let handle = signals.handle();
    if publish_signals.send(signals).is_err() {
        terminate_for_sigint();
    }
    Ok(Dispatcher {
        _handle: handle,
        _relay: relay,
    })
}

/// Relays forever; an unexpected return or panic terminates fail-closed.
#[cfg(unix)]
fn signal_relay(signals: &mut Signals) -> ! {
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        for _signal in signals.forever() {
            dispatch_sigint();
        }
    }));
    drop(outcome);
    terminate_for_sigint()
}

/// Routes SIGINT to the subscriber or terminates while vacant or poisoned.
#[cfg(unix)]
fn dispatch_sigint() {
    let requested = match SUBSCRIBER.lock() {
        Ok(registry) => registry.as_ref().and_then(Subscriber::delivery),
        Err(_poisoned) => None,
    };
    match requested {
        Some(delivery) => delivery.interrupt(),
        None => terminate_for_sigint(),
    }
}

/// Terminates with the conventional shell status for SIGINT.
#[cfg(unix)]
#[expect(
    clippy::exit,
    reason = "vacant SIGINT must retain the conventional process policy"
)]
fn terminate_for_sigint() -> ! {
    process::exit(SIGINT_EXIT_CODE)
}

/// Borrows the exclusive subscriber registry or refuses poison.
#[cfg(unix)]
fn subscriber() -> Result<MutexGuard<'static, Option<Subscriber>>, Error> {
    SUBSCRIBER
        .lock()
        .map_err(|_poisoned| Error::RegistryPoisoned)
}

/// Clears only the exact subscriber identity, including on poison recovery.
#[cfg(unix)]
fn clear_subscriber(token: &Arc<SubscriberToken>) -> Result<(), Error> {
    let (mut subscriber, poisoned) = match SUBSCRIBER.lock() {
        Ok(subscriber) => (subscriber, false),
        Err(poisoned) => (poisoned.into_inner(), true),
    };
    let identity_matches = subscriber
        .as_ref()
        .is_some_and(|registered| Arc::ptr_eq(&registered.token, token));
    if identity_matches {
        subscriber.take();
    }
    if poisoned {
        return Err(Error::RegistryPoisoned);
    }
    if !identity_matches {
        return Err(Error::RegistryIdentity);
    }
    Ok(())
}

#[cfg(unix)]
#[expect(
    clippy::missing_trait_methods,
    reason = "the compiler-owned pin_drop default is not a callable surface"
)]
impl Drop for Subscription {
    fn drop(&mut self) {
        if let Some(token) = self.token.take() {
            let _result = clear_subscriber(&token);
        }
    }
}

#[cfg(all(test, unix))]
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::panic,
    reason = "panic controls prove setup, operation, registry, and relay finalization"
)]
#[expect(
    clippy::tests_outside_test_module,
    reason = "the module is constructively gated by cfg(all(test, unix))"
)]
mod tests {
    #[cfg(unix)]
    use super::{
        Arc, DISPATCHER, Error, SIGINT_EXIT_CODE, SUBSCRIBER, Subscription, dispatcher,
        with_ctrl_c, with_ctrl_c_observed,
    };
    #[cfg(unix)]
    use core::hint::black_box;
    #[cfg(unix)]
    use core::panic::AssertUnwindSafe;
    #[cfg(unix)]
    use core::ptr;
    #[cfg(unix)]
    use core::sync::atomic::{AtomicBool, Ordering};
    #[cfg(unix)]
    use core::time::Duration;
    #[cfg(unix)]
    use rust_test_isolator::process::{
        Cancellation, CancellationCause, ChildRequest, Executor as _, ProcessExecutor,
        StdoutCapture,
    };
    #[cfg(unix)]
    use std::panic::catch_unwind;
    #[cfg(unix)]
    use std::path::{Path, PathBuf};
    #[cfg(unix)]
    use std::process::{Child, Command, ExitStatus, Stdio};
    #[cfg(unix)]
    use std::sync::mpsc;
    #[cfg(unix)]
    use std::sync::{Mutex, MutexGuard};
    #[cfg(unix)]
    use std::thread;
    #[cfg(unix)]
    use std::{env, fs};

    #[cfg(unix)]
    const CHILD_ROLE: &str = "RUST_TEST_ISOLATOR_SIGNAL_CHILD";

    #[cfg(unix)]
    const FIXTURE_ROOT: &str = "RUST_TEST_ISOLATOR_SIGNAL_FIXTURE";

    #[cfg(unix)]
    const VACANT_AFTER_CLEAR: &str = "vacant-after-clear";

    #[cfg(unix)]
    const VACANT_AFTER_CLEAR_TEST: &str =
        "interrupt::tests::vacant_after_clear_terminates_with_status_130";

    #[cfg(unix)]
    const VACANT_NO_SUBSCRIBER: &str = "vacant-no-subscriber";

    #[cfg(unix)]
    const VACANT_NO_SUBSCRIBER_TEST: &str =
        "interrupt::tests::vacant_before_publication_terminates_with_status_130";

    #[cfg(unix)]
    const OCCUPIED_SUBSCRIBER: &str = "occupied-subscriber";

    #[cfg(unix)]
    const OCCUPIED_SUBSCRIBER_TEST: &str =
        "interrupt::tests::occupied_subscriber_acknowledges_repeated_sigint";

    #[cfg(unix)]
    const SUCCESS_EXIT_CODE: i32 = 0;

    /// Serializes process-global signal ownership across this test module.
    #[cfg(unix)]
    static SIGNAL_TEST: Mutex<()> = Mutex::new(());

    #[cfg(unix)]
    fn signal_test() -> MutexGuard<'static, ()> {
        match SIGNAL_TEST.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    #[cfg(unix)]
    fn publish_record(path: &Path, bytes: &[u8]) {
        let temporary = path.with_extension("tmp");
        fs::write(&temporary, bytes).expect("the complete record must be written");
        fs::rename(temporary, path).expect("the complete record must be published atomically");
    }

    #[cfg(unix)]
    fn child_role() -> Option<String> {
        env::var(CHILD_ROLE).ok()
    }

    #[cfg(unix)]
    fn fixture_root() -> PathBuf {
        env::var_os(FIXTURE_ROOT)
            .map(PathBuf::from)
            .expect("the subprocess fixture root must be supplied")
    }

    #[cfg(unix)]
    fn wait_for_record(child: &mut Child, path: &Path, expected: &[u8]) -> bool {
        let attempts: u16 = 1_000;
        for _attempt in 0..attempts {
            if fs::read(path).is_ok_and(|bytes| bytes == expected) {
                return true;
            }
            if child
                .try_wait()
                .expect("the subprocess state must be observable")
                .is_some()
            {
                return false;
            }
            thread::sleep(Duration::from_millis(1));
        }
        false
    }

    #[cfg(unix)]
    fn wait_for_exit(child: &mut Child, release: &Path) -> ExitStatus {
        let attempts: u16 = 1_000;
        for _attempt in 0..attempts {
            if let Some(status) = child
                .try_wait()
                .expect("the subprocess state must be observable")
            {
                return status;
            }
            thread::sleep(Duration::from_millis(1));
        }
        publish_record(release, b"release\n");
        child
            .wait()
            .expect("the bounded release must let the subprocess join")
    }

    #[cfg(unix)]
    fn spawn_current_test(test: &str, role: &str, fixture: &Path) -> Child {
        Command::new(env::current_exe().expect("the test executable must be known"))
            .args(["--exact", test, "--nocapture"])
            .env(CHILD_ROLE, role)
            .env(FIXTURE_ROOT, fixture)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("the signal subprocess must start")
    }

    #[cfg(unix)]
    fn signal_child(child: &Child) {
        let status = Command::new("kill")
            .args(["-INT", &child.id().to_string()])
            .status()
            .expect("the SIGINT sender must run");
        assert!(status.success(), "SIGINT must reach the subprocess");
    }

    #[cfg(unix)]
    fn run_vacant_after_clear_child() {
        let fixture = fixture_root();
        let ready = fixture.join("ready");
        let release = fixture.join("release");
        let after_signal = fixture.join("after-signal");
        with_ctrl_c(|_cancellation| ())
            .expect("the subscriber must clear before the vacant signal");
        publish_record(&ready, b"vacant\n");
        while !release.exists() {
            thread::sleep(Duration::from_millis(1));
        }
        publish_record(&after_signal, b"survived\n");
    }

    #[cfg(unix)]
    fn run_vacant_no_subscriber_child() {
        let fixture = fixture_root();
        let ready = fixture.join("ready");
        let release = fixture.join("release");
        let after_signal = fixture.join("after-signal");
        let _dispatcher = dispatcher().expect("the process dispatcher must install once");
        publish_record(&ready, b"vacant\n");
        while !release.exists() {
            thread::sleep(Duration::from_millis(1));
        }
        publish_record(&after_signal, b"survived\n");
    }

    #[cfg(unix)]
    fn run_occupied_subscriber_child() {
        let fixture = fixture_root();
        let admitted = fixture.join("admitted");
        let child_release = fixture.join("child-release");
        let observed_first = fixture.join("observed-first");
        let observed_second = fixture.join("observed-second");
        let subscriber_release = fixture.join("subscriber-release");
        let request = ChildRequest {
            program: "sh".to_owned(),
            arguments: vec![
                "-c".to_owned(),
                "printf 'admitted\\n' > \"$1.tmp\"; \
                 mv \"$1.tmp\" \"$1\"; \
                 while [ ! -e \"$2\" ]; do sleep 0.01; done"
                    .to_owned(),
                "signal-child".to_owned(),
                admitted.display().to_string(),
                child_release.display().to_string(),
            ],
            directory: fixture,
            environment: Vec::new(),
            stdout_capture: StdoutCapture::Diagnostic,
        };

        let cause = with_ctrl_c_observed(|cancellation, subscription| {
            let execution = ProcessExecutor
                .execute_cancellable(&request, cancellation)
                .expect("the admitted child cancellation must retain exact evidence");
            assert!(
                execution.is_cancelled(),
                "the admitted child must return exact cancellation evidence"
            );
            subscription
                .wait_for_dispatch()
                .expect("the first real SIGINT dispatch must be acknowledged");
            assert_eq!(
                cancellation.cause(),
                Some(CancellationCause::Interrupt),
                "the first acknowledged dispatch must request Interrupt"
            );
            publish_record(&observed_first, b"first-interrupt\n");
            subscription
                .wait_for_dispatch()
                .expect("the second real SIGINT dispatch must be acknowledged");
            assert_eq!(
                cancellation.cause(),
                Some(CancellationCause::Interrupt),
                "the second acknowledged dispatch must preserve Interrupt"
            );
            publish_record(&observed_second, b"second-interrupt\n");
            while !subscriber_release.exists() {
                thread::sleep(Duration::from_millis(1));
            }
            cancellation.cause()
        })
        .expect("the occupied subscriber must clear after its child is reaped");

        assert_eq!(
            cause,
            Some(CancellationCause::Interrupt),
            "repeated acknowledged dispatch must remain one-way Interrupt"
        );
    }

    #[cfg(unix)]
    #[test]
    fn signal_adapter_is_not_a_public_library_module() {
        const LIB_SOURCE: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/lib.rs"));
        black_box(super::run);

        assert!(!LIB_SOURCE.contains("pub mod interrupt;"));
    }

    #[cfg(unix)]
    #[test]
    fn signal_source_uses_no_yield_bound() {
        const SOURCE: &str = include_str!("interrupt.rs");

        assert!(!SOURCE.contains(concat!("yield_", "now")));
    }

    #[cfg(unix)]
    #[test]
    fn vacant_after_clear_terminates_with_status_130() {
        if child_role().as_deref() == Some(VACANT_AFTER_CLEAR) {
            run_vacant_after_clear_child();
            return;
        }
        let fixture = tempfile::tempdir().expect("the subprocess fixture must exist");
        let ready = fixture.path().join("ready");
        let release = fixture.path().join("release");
        let after_signal = fixture.path().join("after-signal");
        let mut child =
            spawn_current_test(VACANT_AFTER_CLEAR_TEST, VACANT_AFTER_CLEAR, fixture.path());
        let published = wait_for_record(&mut child, &ready, b"vacant\n");
        assert!(published, "the vacant subscriber state must be published");

        signal_child(&child);
        let status = wait_for_exit(&mut child, &release);

        assert_eq!(status.code(), Some(SIGINT_EXIT_CODE));
        assert!(!after_signal.exists());
    }

    #[cfg(unix)]
    #[test]
    fn vacant_before_publication_terminates_with_status_130() {
        if child_role().as_deref() == Some(VACANT_NO_SUBSCRIBER) {
            run_vacant_no_subscriber_child();
            return;
        }
        let fixture = tempfile::tempdir().expect("the subprocess fixture must exist");
        let ready = fixture.path().join("ready");
        let release = fixture.path().join("release");
        let after_signal = fixture.path().join("after-signal");
        let mut child = spawn_current_test(
            VACANT_NO_SUBSCRIBER_TEST,
            VACANT_NO_SUBSCRIBER,
            fixture.path(),
        );
        let published = wait_for_record(&mut child, &ready, b"vacant\n");
        assert!(published, "the initial vacant state must be published");

        signal_child(&child);
        let status = wait_for_exit(&mut child, &release);

        assert_eq!(status.code(), Some(SIGINT_EXIT_CODE));
        assert!(!after_signal.exists());
    }

    #[cfg(unix)]
    #[test]
    fn occupied_subscriber_acknowledges_repeated_sigint() {
        if child_role().as_deref() == Some(OCCUPIED_SUBSCRIBER) {
            run_occupied_subscriber_child();
            return;
        }
        let fixture = tempfile::tempdir().expect("the subprocess fixture must exist");
        let admitted = fixture.path().join("admitted");
        let child_release = fixture.path().join("child-release");
        let observed_first = fixture.path().join("observed-first");
        let observed_second = fixture.path().join("observed-second");
        let subscriber_release = fixture.path().join("subscriber-release");
        let mut child = spawn_current_test(
            OCCUPIED_SUBSCRIBER_TEST,
            OCCUPIED_SUBSCRIBER,
            fixture.path(),
        );
        let published = wait_for_record(&mut child, &admitted, b"admitted\n");
        assert!(published, "the real child admission must be published");

        signal_child(&child);
        let first = wait_for_record(&mut child, &observed_first, b"first-interrupt\n");
        if !first {
            publish_record(&child_release, b"release\n");
        }
        assert!(first, "the first SIGINT dispatch must be acknowledged");
        signal_child(&child);
        let second = wait_for_record(&mut child, &observed_second, b"second-interrupt\n");
        assert!(second, "the second SIGINT dispatch must be acknowledged");
        publish_record(&subscriber_release, b"release\n");
        let status = wait_for_exit(&mut child, &subscriber_release);

        assert_eq!(status.code(), Some(SUCCESS_EXIT_CODE));
        assert_eq!(
            fs::read(observed_first).expect("the first acknowledgement must remain"),
            b"first-interrupt\n"
        );
        assert_eq!(
            fs::read(observed_second).expect("the second acknowledgement must remain"),
            b"second-interrupt\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn repeated_invocations_reuse_one_dispatcher_and_fresh_cancellation() {
        let _serial = signal_test();
        let dispatcher_first = dispatcher().expect("the dispatcher must install");
        let first =
            with_ctrl_c(Cancellation::interrupted).expect("the first subscriber must complete");
        let second =
            with_ctrl_c(Cancellation::interrupted).expect("the second subscriber must complete");
        let dispatcher_second = dispatcher().expect("the dispatcher must be retained");

        assert_eq!((first, second), (false, false));
        assert!(ptr::eq(dispatcher_first, dispatcher_second));
        assert!(DISPATCHER.get().is_some());
    }

    #[cfg(unix)]
    #[test]
    fn reentrant_registration_refuses_without_replacing_the_owner() {
        let _serial = signal_test();
        let nested = with_ctrl_c(|_owner| with_ctrl_c(|_foreign| ()))
            .expect("the outer subscriber must complete");

        assert_eq!(nested, Err(Error::Active));
    }

    #[cfg(unix)]
    #[test]
    fn operation_panic_still_releases_the_subscriber() {
        let _serial = signal_test();
        let payload = catch_unwind(AssertUnwindSafe(|| {
            let _never = with_ctrl_c::<()>(|_cancellation| panic!("operation panic"));
        }));
        let reused = with_ctrl_c(Cancellation::interrupted);

        assert!(payload.is_err());
        assert_eq!(reused, Ok(false));
    }

    #[cfg(unix)]
    #[test]
    fn dropping_subscription_clears_only_its_identity() {
        let _serial = signal_test();
        let _dispatcher = dispatcher().expect("the dispatcher must install");
        let cancellation = Arc::new(Cancellation::new());
        let subscription = Subscription::publish(Arc::downgrade(&cancellation))
            .expect("the direct subscriber must publish");

        drop(subscription);
        let reused = with_ctrl_c(Cancellation::interrupted);

        assert_eq!(reused, Ok(false));
        assert!(
            SUBSCRIBER
                .lock()
                .expect("the registry must remain healthy")
                .is_none()
        );
    }

    #[cfg(unix)]
    #[test]
    fn poisoned_registry_refuses_before_running_the_operation() {
        let _serial = signal_test();
        let _payload = catch_unwind(AssertUnwindSafe(|| {
            let _guard = SUBSCRIBER.lock().expect("the registry must start healthy");
            panic!("registry poison");
        }));
        let operation_ran = AtomicBool::new(false);

        let result = with_ctrl_c(|_cancellation| {
            operation_ran.store(true, Ordering::SeqCst);
        });
        SUBSCRIBER.clear_poison();

        assert_eq!(result, Err(Error::RegistryPoisoned));
        assert!(!operation_ran.load(Ordering::SeqCst));
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_subscription_refuses_before_running_its_operation() {
        let _serial = signal_test();
        let (owner_ready, wait_for_owner) = mpsc::sync_channel(0);
        let (release_owner, owner_release) = mpsc::sync_channel(0);
        let owner = thread::spawn(move || {
            with_ctrl_c(|_cancellation| {
                owner_ready
                    .send(())
                    .expect("the owner admission must be observed");
                owner_release
                    .recv()
                    .expect("the owner subscriber must be released");
            })
        });
        wait_for_owner
            .recv()
            .expect("the owner subscriber must publish");
        let foreign_ran = AtomicBool::new(false);

        let foreign = with_ctrl_c(|_cancellation| {
            foreign_ran.store(true, Ordering::SeqCst);
        });
        release_owner
            .send(())
            .expect("the owner subscriber must finish");
        let owner_result = owner.join().expect("the owner thread must join");

        assert_eq!(foreign, Err(Error::Active));
        assert!(!foreign_ran.load(Ordering::SeqCst));
        assert_eq!(owner_result, Ok(()));
    }
}

#[cfg(all(test, not(unix)))]
#[expect(
    clippy::tests_outside_test_module,
    reason = "the module is constructively gated by cfg(all(test, not(unix)))"
)]
mod non_unix_tests {
    use super::{Error, with_ctrl_c};
    use core::cell::Cell;

    #[test]
    fn unsupported_refuses_before_running_the_operation() {
        let operation_ran = Cell::new(false);

        let result = with_ctrl_c(|_cancellation| operation_ran.set(true));

        assert_eq!(
            result,
            Err(Error::Unsupported),
            "non-Unix test execution must retain the exact typed refusal"
        );
        assert!(
            !operation_ran.get(),
            "non-Unix refusal must precede the supplied operation"
        );
    }
}
