//! Unit tests for [`pmi::probe_tls_reachable`]: a raw rustls handshake against a
//! tokio-rustls TLS server built from the same fixtures as `tests/zenoh_tls.rs`
//! (`minica_ca.pem` CA, `server_localhost.pem` leaf with SAN `localhost`, and its
//! key). Deliberately needs neither `build_zenoh` nor a compiled `zenohd`: the
//! probe is a pure TLS handshake, so the test stands up its own bare TLS acceptor
//! rather than a zenoh router.

#![cfg(feature = "zenoh")]

mod probe_tls_tests {
    use pmi::{TlsConfig, probe_tls_reachable};
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio_rustls::TlsAcceptor;
    use tokio_rustls::rustls::ServerConfig;

    const CA_PEM: &[u8] = include_bytes!("fixtures/minica_ca.pem");
    const SERVER_CERT_PEM: &[u8] = include_bytes!("fixtures/server_localhost.pem");
    const SERVER_KEY_PEM: &[u8] = include_bytes!("fixtures/server_localhost.key");

    const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

    /// Writes the embedded CA PEM to a tempfile and returns it. `TlsConfig::client`
    /// takes a filesystem path, so the fixture bytes are materialized. The returned
    /// `TempPath` keeps the file alive until dropped at end of test.
    fn ca_tempfile() -> tempfile::TempPath {
        let mut f = tempfile::NamedTempFile::new().expect("create CA tempfile");
        f.write_all(CA_PEM).expect("write CA tempfile");
        f.flush().expect("flush CA tempfile");
        f.into_temp_path()
    }

    /// Builds a tokio-rustls `TlsAcceptor` serving the `localhost` server leaf and
    /// its key (loaded from the embedded fixtures).
    fn server_acceptor() -> TlsAcceptor {
        let chain = rustls_pemfile::certs(&mut &SERVER_CERT_PEM[..])
            .collect::<Result<Vec<_>, _>>()
            .expect("parse server cert chain");
        let key = rustls_pemfile::private_key(&mut &SERVER_KEY_PEM[..])
            .expect("read server key")
            .expect("server key present");
        // Name the `ring` crypto provider explicitly: rustls is built with both
        // its `ring` and `aws-lc-rs` features in this tree, so it cannot pick a
        // process-default provider and a bare `ServerConfig::builder()` panics.
        let config = ServerConfig::builder_with_provider(Arc::new(
            tokio_rustls::rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .expect("default protocol versions")
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .expect("build server config");
        TlsAcceptor::from(Arc::new(config))
    }

    /// Binds a TLS acceptor on `127.0.0.1:0`, spawns an accept loop that performs
    /// the TLS handshake on each connection (then drops it), and returns the bound
    /// port. The loop task lives for the duration of the test process.
    async fn start_tls_server() -> u16 {
        let acceptor = server_acceptor();
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind tls test listener");
        let port = listener.local_addr().expect("local addr").port();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    // Complete the handshake, then drop: the probe only needs the
                    // handshake to finish to consider the link validated.
                    let _ = acceptor.accept(stream).await;
                });
            }
        });
        port
    }

    /// Correct CA + matching server name (`localhost` SAN) → the handshake
    /// validates. We dial `localhost`, which resolves to the `127.0.0.1` listener
    /// while still matching the leaf's SAN.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn correct_ca_and_name_succeeds() {
        let port = start_tls_server().await;
        let ca = ca_tempfile();
        let tls = TlsConfig::client(PathBuf::from(&*ca));

        let result = probe_tls_reachable("localhost", port, &tls, PROBE_TIMEOUT).await;
        assert!(result.is_ok(), "expected Ok, got {result:?}");
    }

    /// No CA → system roots, which do not trust the private `minica` CA, so the
    /// chain cannot be validated.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn untrusted_system_roots_fails() {
        let port = start_tls_server().await;
        let tls = TlsConfig::default();

        let result = probe_tls_reachable("localhost", port, &tls, PROBE_TIMEOUT).await;
        assert!(
            result.is_err(),
            "expected Err (untrusted CA), got {result:?}"
        );
    }

    /// Correct CA but a server name (`127.0.0.1`) that does not match the leaf's
    /// SAN (`localhost`) → name verification (always on) rejects it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn name_mismatch_fails() {
        let port = start_tls_server().await;
        let ca = ca_tempfile();
        let tls = TlsConfig::client(PathBuf::from(&*ca));

        let result = probe_tls_reachable("127.0.0.1", port, &tls, PROBE_TIMEOUT).await;
        assert!(
            result.is_err(),
            "expected Err (name mismatch), got {result:?}"
        );
    }

    /// A peer that completes the TCP accept but never drives the TLS handshake
    /// fails the probe at its one deadline: the connect and the handshake
    /// share it, so a probe whose connect took part of the timeout has only the
    /// rest of it for the handshake, never a whole timeout again. Guards the
    /// single-deadline bound the daemon's federation ack budget relies on.
    ///
    /// The clock of the test is paused: it moves only when the test moves it,
    /// or when the runtime has nothing to do, and then it jumps to the next
    /// timer. The test polls the probe once by hand, so the probe takes its
    /// deadline and starts its connect. The listener accepts that connection
    /// in a blocking task: tokio does not move a paused clock while a blocking
    /// task runs, and the kernel gives a connection to accept only after the
    /// handshake of the client. So the connect of the probe is complete before
    /// the clock moves. Then the test moves the clock by most of the timeout
    /// before the probe sees its connect complete, as a slow connect would.
    /// The probe must fail in its TLS handshake at its deadline, one timeout
    /// after its start.
    #[tokio::test(start_paused = true)]
    async fn a_stalled_handshake_fails_at_the_deadline_of_the_whole_probe() {
        const TIMEOUT: Duration = Duration::from_secs(1);
        const CONNECT_TOOK: Duration = Duration::from_millis(750);
        let listener =
            std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind the stalling listener");
        let port = listener.local_addr().expect("local addr").port();

        let ca = ca_tempfile();
        let tls = TlsConfig::client(PathBuf::from(&*ca));
        let started = tokio::time::Instant::now();
        let mut probe = std::pin::pin!(probe_tls_reachable("127.0.0.1", port, &tls, TIMEOUT));
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(probe.as_mut().poll(cx).is_pending()))
                .await,
            "the probe waits for its connect"
        );
        // The held stream never performs the TLS handshake, so the handshake
        // of the probe stalls to its deadline.
        let _held = tokio::task::spawn_blocking(move || listener.accept())
            .await
            .expect("the accept task")
            .expect("accept the connection of the probe");
        tokio::time::advance(CONNECT_TOOK).await;

        let error = probe.await.expect_err("a stalled handshake must fail");
        assert!(
            error.contains("TLS handshake"),
            "the handshake is what timed out: {error}"
        );
        assert_eq!(
            started.elapsed(),
            TIMEOUT,
            "the probe fails at the deadline it took at its start"
        );
    }

    /// A port with no listener → the connect (or handshake) fails within the
    /// timeout, returning `Err` rather than hanging.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unreachable_port_fails_within_timeout() {
        // Reserve then release a port so nothing is listening on it.
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("reserve port");
        let port = listener.local_addr().expect("local addr").port();
        drop(listener);

        let ca = ca_tempfile();
        let tls = TlsConfig::client(PathBuf::from(&*ca));

        let result = probe_tls_reachable("127.0.0.1", port, &tls, Duration::from_secs(2)).await;
        assert!(
            result.is_err(),
            "expected Err (unreachable port), got {result:?}"
        );
    }
}
