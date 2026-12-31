//! Off-request-path readiness evaluator with bounded discriminators and staleness expiry.
//!
//! See `ARCHITECTURE.md` § Health Checks for why readiness runs in a background
//! task rather than inside the HTTP handler.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use tokio::time::Instant;

/// How often the background evaluator re-runs dependency checks.
pub const EVALUATION_INTERVAL: Duration = Duration::from_secs(5);

/// Maximum time one evaluation pass may take before being abandoned as `"timeout"`.
///
/// Sits outside the platform's 1-second kubelet probe timeout on purpose: it bounds
/// a wedged dependency rather than racing the kubelet.
pub const CHECK_BUDGET: Duration = Duration::from_millis(1500);

/// Maximum age of a stored verdict before `/readyz` treats it as `"stale"`.
///
/// Ensures a panicked or stalled evaluator cannot leave a pod reporting ready forever.
pub const VERDICT_MAX_AGE: Duration = Duration::from_secs(15);

/// Bounded failure returned by a readiness probe closure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// Closed-set `&'static str` safe to publish on an unauthenticated `/readyz`.
    pub discriminator: &'static str,
    /// Full diagnostic cause written to logs only.
    pub cause: String,
}

impl Failure {
    /// Creates a new readiness failure.
    #[must_use]
    pub fn new(discriminator: &'static str, cause: impl Into<String>) -> Self {
        Self {
            discriminator,
            cause: cause.into(),
        }
    }
}

/// Snapshot returned to the `/readyz` handler in microseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Every required dependency passed within `VERDICT_MAX_AGE`.
    Ready,
    /// At least one dependency failed, timed out, has not completed yet, or went stale.
    NotReady(&'static str),
}

#[derive(Debug, Clone)]
struct StoredState {
    verdict: Verdict,
    recorded_at: Instant,
}

/// Boxed async readiness check closure built in a binary's composition root.
pub type CheckFn =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Result<(), Failure>> + Send>> + Send + Sync>;

/// Thread-safe handle read by `/readyz` and updated by the background evaluator.
#[derive(Clone)]
pub struct Readiness {
    state: Arc<RwLock<Option<StoredState>>>,
    max_age: Duration,
}

impl Readiness {
    /// Creates a readiness handle whose initial state is not-ready (`"starting"`).
    #[must_use]
    pub fn new() -> Self {
        Self::with_max_age(VERDICT_MAX_AGE)
    }

    /// Creates a readiness handle with a custom staleness window (for tests).
    #[must_use]
    pub fn with_max_age(max_age: Duration) -> Self {
        Self {
            state: Arc::new(RwLock::new(None)),
            max_age,
        }
    }

    /// Wraps any fallible async probe closure into a [`CheckFn`] with a bounded discriminator.
    pub fn probe<F, Fut, E>(discriminator: &'static str, check: F) -> CheckFn
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), E>> + Send + 'static,
        E: std::fmt::Display + 'static,
    {
        Arc::new(move || {
            let fut = check();
            Box::pin(async move {
                fut.await
                    .map_err(|err| Failure::new(discriminator, err.to_string()))
            })
        })
    }

    /// Creates a readiness handle pinned to a fixed verdict (for router unit tests).
    #[must_use]
    pub fn pinned(verdict: Verdict) -> Self {
        let handle = Self::new();
        handle.record(verdict);
        handle
    }

    /// Reads the current verdict without awaiting any I/O.
    #[must_use]
    pub fn verdict(&self) -> Verdict {
        let guard = self.state.read().expect("readiness lock poisoned");
        let Some(stored) = guard.as_ref() else {
            return Verdict::NotReady("starting");
        };
        if stored.recorded_at.elapsed() > self.max_age {
            return Verdict::NotReady("stale");
        }
        stored.verdict
    }

    /// Evaluates `check` once inside `budget`, logging any failure and storing the verdict.
    pub async fn evaluate_once(&self, check: &CheckFn, budget: Duration) -> Verdict {
        let outcome = match tokio::time::timeout(budget, (check)()).await {
            Ok(Ok(())) => Verdict::Ready,
            Ok(Err(failure)) => {
                tracing::error!(
                    discriminator = failure.discriminator,
                    cause = %failure.cause,
                    "readiness check failed"
                );
                Verdict::NotReady(failure.discriminator)
            }
            Err(_) => {
                tracing::error!(
                    discriminator = "timeout",
                    budget_ms = budget.as_millis() as u64,
                    "readiness check exceeded budget"
                );
                Verdict::NotReady("timeout")
            }
        };
        self.record(outcome);
        outcome
    }

    /// Spawns the background evaluator loop until `shutdown` resolves.
    pub fn spawn_evaluator<S>(&self, check: CheckFn, shutdown: S) -> tokio::task::JoinHandle<()>
    where
        S: Future<Output = ()> + Send + 'static,
    {
        let handle = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(EVALUATION_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            tokio::pin!(shutdown);

            loop {
                tokio::select! {
                    biased;
                    () = &mut shutdown => break,
                    _ = interval.tick() => {
                        let _ = handle.evaluate_once(&check, CHECK_BUDGET).await;
                    }
                }
            }
        })
    }

    fn record(&self, verdict: Verdict) {
        let mut guard = self.state.write().expect("readiness lock poisoned");
        *guard = Some(StoredState {
            verdict,
            recorded_at: Instant::now(),
        });
    }
}

impl Default for Readiness {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use tracing::field::{Field, Visit};
    use tracing_subscriber::layer::{Context, SubscriberExt};

    use super::*;

    #[test]
    fn initial_verdict_is_not_ready_starting() {
        let readiness = Readiness::new();
        assert_eq!(readiness.verdict(), Verdict::NotReady("starting"));
    }

    #[tokio::test(start_paused = true)]
    async fn slow_check_hits_budget_and_reports_timeout() {
        let readiness = Readiness::new();
        let slow = Readiness::probe("database", || async {
            tokio::time::sleep(Duration::from_secs(10)).await;
            Ok::<(), &'static str>(())
        });

        let verdict = readiness.evaluate_once(&slow, CHECK_BUDGET).await;
        assert_eq!(verdict, Verdict::NotReady("timeout"));
        assert_eq!(readiness.verdict(), Verdict::NotReady("timeout"));
    }

    #[tokio::test(start_paused = true)]
    async fn stored_verdict_expires_to_stale() {
        let readiness = Readiness::with_max_age(Duration::from_secs(5));
        let ok = Readiness::probe("database", || async { Ok::<(), &'static str>(()) });

        assert_eq!(
            readiness.evaluate_once(&ok, CHECK_BUDGET).await,
            Verdict::Ready
        );
        assert_eq!(readiness.verdict(), Verdict::Ready);

        tokio::time::advance(Duration::from_secs(6)).await;
        assert_eq!(readiness.verdict(), Verdict::NotReady("stale"));
    }

    #[derive(Clone, Default)]
    struct ErrorRecorder(Arc<Mutex<Vec<String>>>);

    struct MessageVisitor(String);

    impl Visit for MessageVisitor {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            if !self.0.is_empty() {
                self.0.push(' ');
            }
            self.0.push_str(&format!("{}={:?}", field.name(), value));
        }
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for ErrorRecorder {
        fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
            if *event.metadata().level() == tracing::Level::ERROR {
                let mut visitor = MessageVisitor(String::new());
                event.record(&mut visitor);
                self.0.lock().unwrap().push(visitor.0);
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn failing_check_emits_error_log_with_cause() {
        let recorder = ErrorRecorder::default();
        let subscriber = tracing_subscriber::registry().with(recorder.clone());
        let _guard = tracing::subscriber::set_default(subscriber);

        let readiness = Readiness::new();
        let failing = Readiness::probe("database", || async {
            Err::<(), &'static str>("connection refused to pg-primary:5432")
        });

        let verdict = readiness.evaluate_once(&failing, CHECK_BUDGET).await;
        assert_eq!(verdict, Verdict::NotReady("database"));

        let events = recorder.0.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert!(events[0].contains("database"));
        assert!(events[0].contains("connection refused to pg-primary:5432"));
    }

    #[tokio::test]
    async fn spawned_evaluator_runs_and_stops_on_shutdown() {
        let readiness = Readiness::new();
        let ok = Readiness::probe("database", || async { Ok::<(), &'static str>(()) });
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();

        let handle = readiness.spawn_evaluator(ok, async move {
            let _ = rx.await;
        });

        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(readiness.verdict(), Verdict::Ready);

        let _ = tx.send(());
        handle.await.unwrap();
    }
}
