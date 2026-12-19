//! Services the control-socket pokes `peppy platform enroll` and `unenroll`
//! send after they change this machine's enrollment.
//!
//! The router itself is built federated, or standalone, by the builder from
//! the enrollment on disk ([`auth::enrollment`]): a machine enrolled in a
//! platform project runs its honezd under the platform-minted id, dials the
//! project's cloud router over mutual TLS with the enrolled certificate, and
//! opens its application sessions under the project namespace. Both the id
//! and the namespace are fixed for the life of a generation, so a change to
//! the enrollment is never applied to a running router: this task compares
//! what is on disk with what this generation booted under and asks for a
//! generation restart when they differ. The control handler flushes that ack
//! and only then raises the restart, so the CLI always reads it.
//!
//! When nothing changed, a poke verifies the link instead: a real TLS
//! handshake to each endpoint of the cloud router, presenting the enrolled
//! certificate ([`pmi::probe_tls_reachable`]). The link is verified when one
//! endpoint validates, and the outcome names each one that does not. When none
//! does, an expired leaf, an unknown issuer or an unreachable router is
//! reported as [`FederationOutcome::Unreachable`] rather than as a silent
//! reconnect loop. There is no timer and no HTTP here: the router holds its
//! own links open (`reconnect: true`), and the certificate is kept valid by [`super::certificate_renewal`].

use crate::control::{FailedEndpoint, VerifiedLink};
use crate::serve::{ServeAsyncCommand, ServeAsyncHandle};
use auth::{AuthError, Enrollment, FederationIdentity};
use daemon_config::consts::PeppyDirs;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

/// How long a poke waits for the TLS handshake of each endpoint of the cloud
/// router to validate. The handshakes run at the same time, so this bounds all
/// of them together.
/// A healthy handshake is sub-second, so a tight bound keeps the whole poke
/// inside the daemon's ack budget ([`super::federation_control`]'s
/// `ACK_BUDGET`); an unreachable or firewalled router fails the probe within
/// this bound and surfaces promptly as [`FederationOutcome::Unreachable`]
/// rather than as a daemon-side ack timeout.
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Reads the enrollment on disk. A boxed closure so tests can inject a
/// deterministic value in place of the real (file-backed) `enrollment::load`.
pub(crate) type EnrollmentReader = Arc<dyn Fn() -> auth::Result<Option<Enrollment>> + Send + Sync>;

/// The future a [`Prober`] returns: `Ok(())` if the upstream's TLS link
/// validates, `Err(reason)` (human-readable) otherwise.
type ProbeFuture = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;

/// Verifies that the federation link to `host:port` validates with a real TLS
/// handshake presenting the enrolled identity. A boxed async closure so tests
/// can inject a deterministic probe (success/failure + a call counter) in
/// place of the real [`pmi::probe_tls_reachable`], which does network I/O.
type Prober = Arc<dyn Fn(String, u16, pmi::TlsConfig, Duration) -> ProbeFuture + Send + Sync>;

/// The current unix time. Injected so the expiry check is testable without
/// depending on the host clock.
pub(crate) type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// Runs a blocking call (an [`EnrollmentReader`], a renewal) off the async
/// workers. A call that panics is a failure with the panic as its reason.
pub(crate) async fn run_blocking<T: Send + 'static>(
    call: impl FnOnce() -> auth::Result<T> + Send + 'static,
) -> Result<T, BlockingCallFailure> {
    match tokio::task::spawn_blocking(call).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(BlockingCallFailure::Refused(error)),
        Err(panic) => Err(BlockingCallFailure::Panicked(panic.to_string())),
    }
}

/// Why a blocking call did not complete.
#[derive(Debug)]
pub(crate) enum BlockingCallFailure {
    /// The call returned an error.
    Refused(AuthError),
    /// The call panicked, with the panic as text.
    Panicked(String),
}

impl std::fmt::Display for BlockingCallFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(error) => write!(f, "{error}"),
            Self::Panicked(panic) => write!(f, "the call panicked: {panic}"),
        }
    }
}

/// The real prober: a raw TLS handshake against the cloud router (see
/// [`pmi::probe_tls_reachable`]).
fn real_prober() -> Prober {
    Arc::new(|host, port, tls, timeout| -> ProbeFuture {
        Box::pin(async move { pmi::probe_tls_reachable(&host, port, &tls, timeout).await })
    })
}

/// Outcome of one poke, reported back over the control socket so the CLI can
/// tell the user the daemon's federation state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FederationOutcome {
    /// The router runs what the enrollment prescribes: `Some` dialing the
    /// cloud router, with the mutual-TLS link verified through at least one
    /// endpoint; `None` not enrolled, so a standalone router under `local`.
    Applied(Option<VerifiedLink>),
    /// The managed router uses an operator-pinned `ZENOH_CONFIG`, so its
    /// federation belongs to the operator and was neither rendered nor probed.
    Pinned,
    /// The enrollment on disk could not be read (present but malformed, or
    /// missing its material), so nothing can be said about the link.
    Failed(String),
    /// The router is enrolled, but the mutual-TLS link validates through no
    /// endpoint of the cloud router: an expired leaf, an issuer the router does
    /// not trust, or a router that is down or unreachable.
    Unreachable(String),
    /// The enrollment on disk prescribes a different identity (namespace or
    /// pinned id) than this generation booted under. Neither can change on a
    /// live router or session, so the generation restarts; the control handler
    /// owns triggering it after flushing the ack.
    Restart,
}

/// The injectable collaborators one poke needs: the enrollment on disk, the
/// link probe, and the clock the expiry check reads.
struct FederationDeps {
    enrollment: EnrollmentReader,
    prober: Prober,
    clock: Clock,
}

/// A "reconcile now" request from the control socket: compare the enrollment
/// with this generation, verify the link, and reply over `ack`.
pub(crate) struct RefederateRequest {
    pub(crate) ack: oneshot::Sender<FederationOutcome>,
}

/// Sends pokes to the federation task (held by [`FederationControl`]).
///
/// [`FederationControl`]: super::federation_control::FederationControl
pub(crate) type TriggerSender = mpsc::Sender<RefederateRequest>;
/// Receives pokes in the federation task.
pub(crate) type TriggerReceiver = mpsc::Receiver<RefederateRequest>;

/// Background task (a [`ServeAsyncCommand`]) that answers federation pokes for
/// the daemon's lifetime. See the module docs.
pub(crate) struct RouterFederation {
    deps: FederationDeps,
    trigger_rx: TriggerReceiver,
    /// What this generation's router and sessions were built from.
    generation: FederationIdentity,
    /// Whether the router runs an operator-pinned `ZENOH_CONFIG`.
    pinned: bool,
    /// Shared coordinator token: the task tears down when it is cancelled. The
    /// coordinator cancels it when the generation stops for any reason.
    teardown_token: CancellationToken,
}

impl RouterFederation {
    pub(crate) fn new(
        peppy_dirs: PeppyDirs,
        trigger_rx: TriggerReceiver,
        generation: FederationIdentity,
        pinned: bool,
        teardown_token: CancellationToken,
    ) -> Self {
        Self {
            deps: FederationDeps {
                enrollment: Arc::new(move || auth::enrollment::load(&peppy_dirs)),
                prober: real_prober(),
                clock: Arc::new(auth::storage::now_unix),
            },
            trigger_rx,
            generation,
            pinned,
            teardown_token,
        }
    }
}

impl ServeAsyncCommand for RouterFederation {
    fn run(self: Box<Self>) -> ServeAsyncHandle {
        let Self {
            deps,
            trigger_rx,
            generation,
            pinned,
            teardown_token,
        } = *self;
        let future = Box::pin(async move {
            // Race the poke loop against the shared token so the daemon can
            // exit promptly (the loop is otherwise infinite).
            tokio::select! {
                () = serve_pokes(&deps, trigger_rx, &generation, pinned) => {}
                () = teardown_token.cancelled() => {}
            }
            Ok(())
        });
        // No readiness gate: the router boots already federated, so nothing
        // here stands between startup and `serve` reporting ready.
        ServeAsyncHandle::new(future, None)
    }
}

/// Answers pokes until every trigger sender drops (the control listener is
/// gone, only at teardown in practice).
async fn serve_pokes(
    deps: &FederationDeps,
    mut trigger_rx: TriggerReceiver,
    generation: &FederationIdentity,
    pinned: bool,
) {
    while let Some(req) = trigger_rx.recv().await {
        let outcome = reconcile(deps, generation, pinned).await;
        // The CLI may have already given up (read timeout); ignore. On an
        // identity change this acks `Restart`; the control handler flushes that
        // ack and only then raises the in-process restart signal, so the
        // restart is never triggered from this loop.
        let _ = req.ack.send(outcome);
    }
}

/// One poke: read the enrollment, compare it with this generation, and verify
/// the link when there is one to verify.
async fn reconcile(
    deps: &FederationDeps,
    generation: &FederationIdentity,
    pinned: bool,
) -> FederationOutcome {
    // The read is file-backed; keep it off the async worker.
    let reader = Arc::clone(&deps.enrollment);
    let enrollment = match run_blocking(move || reader()).await {
        Ok(enrollment) => enrollment,
        Err(BlockingCallFailure::Refused(error)) => {
            warn!(error = %error, "router federation: the enrollment could not be read");
            return FederationOutcome::Failed(error.to_string());
        }
        Err(BlockingCallFailure::Panicked(panic)) => {
            warn!(error = %panic, "router federation: the enrollment read panicked");
            return FederationOutcome::Failed(format!("enrollment read panicked: {panic}"));
        }
    };

    let on_disk = FederationIdentity::of(enrollment.as_ref());
    if &on_disk != generation {
        info!(
            from = %generation.namespace,
            to = %on_disk.namespace,
            "router federation: the enrollment changed this daemon's identity; requesting a \
             daemon restart (a router id or a session namespace cannot change while live)"
        );
        return FederationOutcome::Restart;
    }
    if pinned {
        warn!(
            "router federation: the managed router uses an operator-pinned ZENOH_CONFIG, so its \
             federation is not managed by the enrollment"
        );
        return FederationOutcome::Pinned;
    }
    let Some(enrollment) = enrollment else {
        return FederationOutcome::Applied(None);
    };

    let now = (deps.clock)();
    if enrollment.certificate.is_expired(now) {
        let expired_at = super::certificate_renewal::rfc3339(enrollment.certificate.not_after);
        warn!(
            expired_at = %expired_at,
            "router federation: the peer certificate has expired; the cloud router refuses the link"
        );
        return FederationOutcome::Unreachable(format!(
            "the peer certificate expired at {expired_at} and the daemon did not renew it; \
             sign in with `peppy platform login` so that the daemon can renew it, or run \
             `peppy platform enroll --replace`"
        ));
    }

    let link = probe_endpoints(&deps.prober, &enrollment).await;
    for endpoint in &link.failed {
        warn!(
            upstream = %endpoint.locator, reason = %endpoint.reason,
            "router federation: the mutual-TLS link to this endpoint of the project's cloud \
             router could not be established; the router keeps retrying"
        );
    }
    if link.verified.is_empty() {
        let failures: Vec<String> = link.failed.iter().map(ToString::to_string).collect();
        return FederationOutcome::Unreachable(failures.join("; "));
    }
    FederationOutcome::Applied(Some(link))
}

/// Probes every endpoint of `enrollment` at the same time, so that one that
/// stalls does not use up the time of the others. The answer keeps the order
/// of the enrollment.
async fn probe_endpoints(prober: &Prober, enrollment: &Enrollment) -> VerifiedLink {
    let tls = enrollment.federation_tls();
    let probes = enrollment
        .document
        .endpoints
        .as_slice()
        .iter()
        .map(|endpoint| {
            let probe = prober(
                endpoint.host().to_string(),
                endpoint.port(),
                tls.clone(),
                PROBE_TIMEOUT,
            );
            async move { (endpoint.locator(), probe.await) }
        });
    let mut link = VerifiedLink {
        verified: Vec::new(),
        failed: Vec::new(),
    };
    for (locator, result) in futures::future::join_all(probes).await {
        match result {
            Ok(()) => link.verified.push(locator),
            Err(reason) => link.failed.push(FailedEndpoint { locator, reason }),
        }
    }
    link
}

#[cfg(test)]
mod tests {
    use super::*;
    use auth::enrollment::EnrollmentDocument;
    use auth::test_support::{self, EXPIRES_AT, ROUTER_HOSTS, ZID};
    use pmi::RouterId;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const LOCATORS: [&str; 2] = ["tls/rtr-a-p.example:7447", "tls/rtr-b-p.example:7447"];

    fn fully_verified() -> FederationOutcome {
        FederationOutcome::Applied(Some(VerifiedLink {
            verified: LOCATORS.map(str::to_string).to_vec(),
            failed: Vec::new(),
        }))
    }

    /// The enrollment under `zid`. The reader is injected, so nothing opens
    /// its material.
    fn enrollment(zid: &str) -> Enrollment {
        Enrollment {
            document: EnrollmentDocument {
                honez_id: RouterId::parse(zid).unwrap(),
                ..test_support::enrollment_document()
            },
            ..test_support::enrollment()
        }
    }

    fn reader(value: Option<Enrollment>) -> EnrollmentReader {
        Arc::new(move || Ok(value.clone()))
    }

    /// A prober returning a fixed result and counting its calls.
    fn counting_prober(result: Result<(), String>) -> (Prober, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let prober: Prober = Arc::new(move |_host, _port, _tls, _timeout| -> ProbeFuture {
            counter.fetch_add(1, Ordering::SeqCst);
            let result = result.clone();
            Box::pin(async move { result })
        });
        (prober, calls)
    }

    /// The uninteresting case: enrolled, a passing probe, a clock well before
    /// the certificate expires. A test overrides the field it is about.
    fn deps() -> FederationDeps {
        FederationDeps {
            enrollment: reader(Some(enrollment(ZID))),
            prober: counting_prober(Ok(())).0,
            clock: Arc::new(|| EXPIRES_AT - 1),
        }
    }

    fn enrolled_generation() -> FederationIdentity {
        FederationIdentity::of(Some(&enrollment(ZID)))
    }

    #[tokio::test]
    async fn an_enrolled_generation_probes_and_reports_applied() {
        let (prober, calls) = counting_prober(Ok(()));
        let deps = FederationDeps { prober, ..deps() };

        let outcome = reconcile(&deps, &enrolled_generation(), false).await;

        assert_eq!(outcome, fully_verified());
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "each endpoint is probed once"
        );
    }

    /// One endpoint that validates puts the machine on the network, whichever
    /// it is, and the outcome names the other one with its reason.
    #[tokio::test]
    async fn one_failing_endpoint_keeps_the_link_verified_and_is_named() {
        for (down, up) in [(0, 1), (1, 0)] {
            let prober: Prober = Arc::new(move |host, _port, _tls, _timeout| -> ProbeFuture {
                let result = if host == ROUTER_HOSTS[down] {
                    Err("connection refused".to_string())
                } else {
                    Ok(())
                };
                Box::pin(async move { result })
            });
            let deps = FederationDeps { prober, ..deps() };

            assert_eq!(
                reconcile(&deps, &enrolled_generation(), false).await,
                FederationOutcome::Applied(Some(VerifiedLink {
                    verified: vec![LOCATORS[up].to_string()],
                    failed: vec![FailedEndpoint {
                        locator: LOCATORS[down].to_string(),
                        reason: "connection refused".to_string(),
                    }],
                }))
            );
        }
    }

    /// The probes run at the same time: each one here ends only once both have
    /// started, so probes in sequence would never end.
    #[tokio::test]
    async fn the_endpoints_are_probed_at_the_same_time() {
        let both_started = Arc::new(tokio::sync::Barrier::new(2));
        let prober: Prober = Arc::new(move |_host, _port, _tls, _timeout| -> ProbeFuture {
            let both_started = Arc::clone(&both_started);
            Box::pin(async move {
                both_started.wait().await;
                Ok(())
            })
        });
        let deps = FederationDeps { prober, ..deps() };

        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            reconcile(&deps, &enrolled_generation(), false),
        )
        .await
        .expect("the probes do not wait for each other");
        assert_eq!(outcome, fully_verified());
    }

    #[tokio::test]
    async fn a_link_that_fails_through_every_endpoint_reports_unreachable() {
        let reason = "received fatal alert: UnknownCA";
        let (prober, calls) = counting_prober(Err(reason.to_string()));
        let deps = FederationDeps { prober, ..deps() };

        let outcome = reconcile(&deps, &enrolled_generation(), false).await;

        let [first, second] = LOCATORS;
        assert_eq!(
            outcome,
            FederationOutcome::Unreachable(format!(
                "no link through {first}: {reason}; no link through {second}: {reason}"
            ))
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    /// The probes dial every endpoint of the enrollment with the enrolled
    /// material, each under the bounded `PROBE_TIMEOUT`.
    #[tokio::test]
    async fn the_probes_receive_the_enrollments_identity_and_bound() {
        type Dial = (String, u16, pmi::TlsConfig, Duration);
        let seen: Arc<Mutex<Vec<Dial>>> = Arc::default();
        let record = Arc::clone(&seen);
        let prober: Prober = Arc::new(move |host, port, tls, timeout| -> ProbeFuture {
            record.lock().unwrap().push((host, port, tls, timeout));
            Box::pin(async { Ok(()) })
        });
        let deps = FederationDeps { prober, ..deps() };

        reconcile(&deps, &enrolled_generation(), false).await;

        let enrolled = enrollment(ZID);
        let tls = enrolled.federation_tls();
        assert_eq!(
            *seen.lock().unwrap(),
            ROUTER_HOSTS.map(|host| (host.to_string(), 7447, tls.clone(), PROBE_TIMEOUT))
        );
        assert_eq!(tls.root_ca_certificate, Some(enrolled.trust_anchor));
        assert_eq!(
            tls.connect_identity,
            Some(pmi::ConnectIdentity {
                certificate: enrolled.peer_certificate,
                private_key: enrolled.peer_key,
            })
        );
        assert!(tls.verify_name_on_connect);
    }

    #[tokio::test]
    async fn a_pinned_router_reports_pinned_and_never_probes() {
        let (prober, calls) = counting_prober(Ok(()));
        let deps = FederationDeps { prober, ..deps() };

        assert_eq!(
            reconcile(&deps, &enrolled_generation(), true).await,
            FederationOutcome::Pinned
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn an_unenrolled_generation_reports_applied_none_and_never_probes() {
        let (prober, calls) = counting_prober(Ok(()));
        let deps = FederationDeps {
            enrollment: reader(None),
            prober,
            ..deps()
        };

        assert_eq!(
            reconcile(&deps, &FederationIdentity::of(None), false).await,
            FederationOutcome::Applied(None)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    /// Every identity change on disk asks for a restart without probing: a
    /// first enrollment under a `local` generation, a re-enrollment that keeps
    /// the project but mints a new id, and an unenrollment.
    #[tokio::test]
    async fn an_identity_change_on_disk_acks_restart_without_probing() {
        let cases: [(&str, EnrollmentReader, FederationIdentity); 3] = [
            (
                "enrolling",
                reader(Some(enrollment(ZID))),
                FederationIdentity::of(None),
            ),
            (
                "re-enrolling with a new id",
                reader(Some(enrollment("7f3a9c1e"))),
                enrolled_generation(),
            ),
            ("unenrolling", reader(None), enrolled_generation()),
        ];
        for (label, enrollment, generation) in cases {
            let (prober, calls) = counting_prober(Ok(()));
            let deps = FederationDeps {
                enrollment,
                prober,
                ..deps()
            };

            assert_eq!(
                reconcile(&deps, &generation, false).await,
                FederationOutcome::Restart,
                "{label}"
            );
            assert_eq!(calls.load(Ordering::SeqCst), 0, "{label}: never probed");
        }
    }

    /// The restart check runs before the pinned check: an operator-pinned
    /// router still restarts its generation so the sessions re-open under the
    /// new namespace.
    #[tokio::test]
    async fn a_pinned_router_still_restarts_on_an_identity_change() {
        let deps = FederationDeps {
            enrollment: reader(None),
            ..deps()
        };
        assert_eq!(
            reconcile(&deps, &enrolled_generation(), true).await,
            FederationOutcome::Restart
        );
    }

    #[tokio::test]
    async fn an_expired_certificate_reports_unreachable_without_probing() {
        let (prober, calls) = counting_prober(Ok(()));
        let deps = FederationDeps {
            prober,
            clock: Arc::new(|| EXPIRES_AT),
            ..deps()
        };

        let outcome = reconcile(&deps, &enrolled_generation(), false).await;

        match outcome {
            FederationOutcome::Unreachable(reason) => {
                assert!(
                    reason.contains("expired")
                        && reason.contains("peppy platform login")
                        && reason.contains("peppy platform enroll --replace"),
                    "{reason}"
                );
            }
            other => panic!("expected Unreachable, got {other:?}"),
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn an_unreadable_enrollment_reports_failed() {
        let failing: EnrollmentReader =
            Arc::new(|| Err(AuthError::Auth("enrollment material missing".into())));
        let deps = FederationDeps {
            enrollment: failing,
            ..deps()
        };

        assert_eq!(
            reconcile(&deps, &enrolled_generation(), false).await,
            FederationOutcome::Failed("enrollment material missing".to_string())
        );
    }

    /// A reader that panics is a failure that carries the panic, not a
    /// crashed federation task.
    #[tokio::test]
    async fn a_panicking_enrollment_read_reports_failed() {
        let panicking: EnrollmentReader = Arc::new(|| panic!("the enrollment read blew up"));
        let deps = FederationDeps {
            enrollment: panicking,
            ..deps()
        };

        match reconcile(&deps, &enrolled_generation(), false).await {
            FederationOutcome::Failed(message) => assert!(
                message.starts_with("enrollment read panicked: ")
                    && message.contains("the enrollment read blew up"),
                "{message}"
            ),
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    /// A poke from the control socket is serviced immediately and acked with
    /// the reconcile outcome; the loop ends when the senders are gone.
    #[tokio::test]
    async fn pokes_are_serviced_and_acked() {
        let (prober, calls) = counting_prober(Ok(()));
        let deps = FederationDeps { prober, ..deps() };
        let (trigger_tx, trigger_rx) = mpsc::channel(8);
        let generation = enrolled_generation();
        let task =
            tokio::spawn(async move { serve_pokes(&deps, trigger_rx, &generation, false).await });

        for _ in 0..2 {
            let (ack_tx, ack_rx) = oneshot::channel();
            trigger_tx
                .send(RefederateRequest { ack: ack_tx })
                .await
                .expect("trigger accepted");
            let outcome = tokio::time::timeout(Duration::from_secs(1), ack_rx)
                .await
                .expect("the poke is serviced immediately")
                .expect("ack sender not dropped");
            assert_eq!(outcome, fully_verified());
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            4,
            "every poke probes each endpoint"
        );

        drop(trigger_tx);
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("the loop ends once the senders are gone")
            .expect("the task did not panic");
    }
}
