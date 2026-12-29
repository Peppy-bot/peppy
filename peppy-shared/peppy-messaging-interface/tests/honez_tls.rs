//! End-to-end TLS transport tests: a real `honezd` router listening on `tls/`
//! and a `connect_to_tls` client completing a TLS handshake and a pub/sub
//! round-trip. This is the *authoritative* check that the `transport.link.tls`
//! block pmi renders is actually accepted by honez: a wrong key would be
//! silently dropped at config parse, so only a live handshake proves it.
//!
//! Gated behind `build_honez` like the other integration tests (it needs the
//! compiled `honezd` binary). Fixture certs live in `tests/fixtures/` and were
//! lifted verbatim from honez 1.10's own `tests/authentication.rs` (a `minica`
//! CA, a `localhost` server leaf, and a client leaf signed by the same CA for
//! the mutual-TLS cases); see that file for provenance. The `p521_*` files are
//! a root and a `localhost` leaf made with `openssl`, with P-521 keys.

#![cfg(feature = "build_honez")]

mod common;

mod honez_tls_tests {
    use crate::common::{
        HONEZ_SERIAL, RECV_TIMEOUT, next_message, next_request, open_client, open_peer, receiver,
        sender, started, test_node_target, wait_for_queryable, wait_for_subscriber,
    };
    use bytes::Bytes;
    use config::node::TopicRetention;
    use config_test_support::hold_dead_loopback_port;
    use pmi::{
        ConnectIdentity, HonezAdapter, HonezNetProtocol, Messenger, MessengerAdapter,
        MessengerBackend, MessengerPublisher, Payload, ProducerRef, PublisherQoS, RouterId,
        SESSION_RECONNECT_PERIOD_MAX_MS, ServiceKind, ServiceQueryKind, ServiceWireReceiver,
        ServiceWireSender, SubscriberBufferSizes, SubscriberQoS, Subscription, TlsConfig,
        TopicBuffer, probe_tls_reachable, render_router_config,
    };
    use std::io::Write;
    use std::path::PathBuf;
    use std::time::Duration;

    const CA_PEM: &[u8] = include_bytes!("fixtures/minica_ca.pem");
    const SERVER_CERT_PEM: &[u8] = include_bytes!("fixtures/server_localhost.pem");
    const SERVER_KEY_PEM: &[u8] = include_bytes!("fixtures/server_localhost.key");
    const CLIENT_CERT_PEM: &[u8] = include_bytes!("fixtures/client_side.pem");
    const CLIENT_KEY_PEM: &[u8] = include_bytes!("fixtures/client_side.key");
    const P521_CA_PEM: &[u8] = include_bytes!("fixtures/p521_ca.pem");
    const P521_CERT_PEM: &[u8] = include_bytes!("fixtures/p521_localhost.pem");
    const P521_KEY_PEM: &[u8] = include_bytes!("fixtures/p521_localhost.key");

    /// Cert files materialized into a tempdir for a single test. honez's TLS
    /// config takes filesystem paths, so the embedded fixtures are written out.
    struct Certs {
        // Held only for its `Drop` (cleans up the tempdir at end of test).
        _dir: tempfile::TempDir,
        ca: PathBuf,
        cert: PathBuf,
        key: PathBuf,
        client_cert: PathBuf,
        client_key: PathBuf,
    }

    /// The RSA certificates of the `minica` CA.
    fn write_certs() -> Certs {
        write_cert_files(
            CA_PEM,
            [SERVER_CERT_PEM, SERVER_KEY_PEM],
            [CLIENT_CERT_PEM, CLIENT_KEY_PEM],
        )
    }

    /// A chain whose keys are all on the curve P-521: the root, and one leaf
    /// for `localhost` that the server and the client both present.
    fn write_p521_certs() -> Certs {
        let leaf = [P521_CERT_PEM, P521_KEY_PEM];
        write_cert_files(P521_CA_PEM, leaf, leaf)
    }

    /// Writes the PEM of a CA, and the certificate and the key of a server and
    /// of a client.
    fn write_cert_files(ca: &[u8], server: [&[u8]; 2], client: [&[u8]; 2]) -> Certs {
        let dir = tempfile::tempdir().expect("create cert tempdir");
        let put = |name: &str, bytes: &[u8]| {
            let path = dir.path().join(name);
            let mut f = std::fs::File::create(&path).expect("create cert file");
            f.write_all(bytes).expect("write cert file");
            path
        };
        let ca = put("ca.pem", ca);
        let cert = put("server.pem", server[0]);
        let key = put("server.key", server[1]);
        let client_cert = put("client.pem", client[0]);
        let client_key = put("client.key", client[1]);
        Certs {
            _dir: dir,
            ca,
            cert,
            key,
            client_cert,
            client_key,
        }
    }

    /// The server leaf's SAN is `localhost`, but we dial `127.0.0.1` (no DNS
    /// resolution ambiguity), so name verification is off, exactly how honez's
    /// own TLS test uses these fixtures. The CA-trust check stays on, which is
    /// what the negative test below exercises.
    fn trusting_client_tls(certs: &Certs) -> TlsConfig {
        TlsConfig {
            verify_name_on_connect: false,
            ..TlsConfig::client(certs.ca.clone())
        }
    }

    /// The client identity the mutual-TLS cases present: a leaf signed by the
    /// same `minica` CA the router trusts, with name verification off for the
    /// same reason as [`trusting_client_tls`].
    fn identified_client_tls(certs: &Certs) -> TlsConfig {
        TlsConfig {
            verify_name_on_connect: false,
            ..TlsConfig::mtls_client(
                certs.ca.clone(),
                ConnectIdentity {
                    certificate: certs.client_cert.clone(),
                    private_key: certs.client_key.clone(),
                },
            )
        }
    }

    /// Starts a `honezd` router listening on `tls/127.0.0.1:<port>` with the
    /// server leaf/key. Returns the owning `Messenger` (drop it to stop honezd)
    /// and the port. `gossip = false`: the router seeds nothing extra here.
    async fn start_tls_router(certs: &Certs) -> (Messenger, u16) {
        start_router_with_tls(TlsConfig::server(certs.cert.clone(), certs.key.clone())).await
    }

    /// A listener that requires every client to present a certificate chained
    /// to the `minica` CA: the shape of a platform project router.
    fn mtls_server_tls(certs: &Certs) -> TlsConfig {
        TlsConfig::mtls_server(certs.cert.clone(), certs.key.clone(), certs.ca.clone())
    }

    /// Like [`start_tls_router`], but with [`mtls_server_tls`].
    async fn start_mtls_router(certs: &Certs) -> (Messenger, u16) {
        start_router_with_tls(mtls_server_tls(certs)).await
    }

    async fn start_router_with_tls(tls: TlsConfig) -> (Messenger, u16) {
        start_router(HonezNetProtocol::Tls, Vec::new(), tls).await
    }

    /// Starts a `honezd` router listening on `<protocol>/127.0.0.1:<port>` that
    /// dials `connect_endpoints` and carries `tls`. Returns the owning
    /// `Messenger` (drop it to stop honezd) and the port.
    async fn start_router(
        protocol: HonezNetProtocol,
        connect_endpoints: Vec<String>,
        tls: TlsConfig,
    ) -> (Messenger, u16) {
        start_router_as(protocol, connect_endpoints, tls, RouterId::generate()).await
    }

    /// [`start_router`] under the honez id `router_id`.
    async fn start_router_as(
        protocol: HonezNetProtocol,
        connect_endpoints: Vec<String>,
        tls: TlsConfig,
        router_id: RouterId,
    ) -> (Messenger, u16) {
        let (_port_holder, port) = hold_dead_loopback_port();
        let router = start_router_on(port, protocol, connect_endpoints, tls, router_id).await;
        (router, port)
    }

    /// Starts a `honezd` router under the honez id `router_id` that listens on
    /// `<protocol>/127.0.0.1:<port>`, dials `connect_endpoints` and carries
    /// `tls`. Returns the owning `Messenger` (drop it to stop honezd) once the
    /// router listens. The caller holds `port` with
    /// [`hold_dead_loopback_port`] until then, so that no other socket takes
    /// the port before the router listens on it.
    async fn start_router_on(
        port: u16,
        protocol: HonezNetProtocol,
        connect_endpoints: Vec<String>,
        tls: TlsConfig,
        router_id: RouterId,
    ) -> Messenger {
        let adapter = HonezAdapter::with_router(
            protocol,
            "127.0.0.1",
            port,
            false,
            SubscriberBufferSizes::default(),
            connect_endpoints,
            Some(tls),
            router_id,
        )
        .expect("build router adapter");
        let mut messenger = Messenger::new(MessengerAdapter::Honez(adapter));
        messenger.start_router().await.expect("start honezd router");
        messenger
    }

    /// Opens a `tls/` client session. A router that `start_router` returned
    /// accepts it: the router listens, and the open waits for the handshake.
    async fn open_tls_client(port: u16, tls: &TlsConfig) -> HonezAdapter {
        started(HonezAdapter::connect_to_tls("127.0.0.1", port, tls.clone()).expect("adapter"))
            .await
    }

    /// Starts a `honezd` router that serves local clients over plaintext `tcp/`
    /// AND *federates* to a remote `tls/` router at `remote_port`, dialing it
    /// with `upstream_tls`. This is the peppy daemon's shape when the machine is
    /// enrolled in a platform project: local nodes speak plaintext loopback, and
    /// only the inter-router hop is encrypted.
    async fn start_federated_router(remote_port: u16, upstream_tls: TlsConfig) -> (Messenger, u16) {
        start_router_federated_to(&[remote_port], upstream_tls).await
    }

    /// [`start_federated_router`] with one remote router at each of
    /// `remote_ports`, as the platform runs two instances of a project router.
    async fn start_router_federated_to(
        remote_ports: &[u16],
        upstream_tls: TlsConfig,
    ) -> (Messenger, u16) {
        let endpoints = remote_ports
            .iter()
            .map(|port| format!("tls/127.0.0.1:{port}"))
            .collect();
        start_router(HonezNetProtocol::Tcp, endpoints, upstream_tls).await
    }

    /// Positive path: a TLS router + two TLS clients complete the handshake and
    /// deliver a message end-to-end. Proves the rendered `transport.link.tls`
    /// block is valid and the encrypted transport actually carries traffic.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn tls_router_and_client_round_trip() {
        const TOPIC: &str = "tls_round_trip";
        let _lock = HONEZ_SERIAL.lock().await;
        let certs = write_certs();
        let (router, port) = start_tls_router(&certs).await;
        let client_tls = trusting_client_tls(&certs);

        let subscriber = open_tls_client(port, &client_tls).await;
        let subscription = subscriber
            .subscribe_topic(
                &receiver(TOPIC),
                SubscriberQoS::Standard,
                TopicRetention::LiveOnly,
                TopicBuffer::Backpressure,
            )
            .await
            .expect("subscribe over tls");

        let mut publisher = open_tls_client(port, &client_tls).await;
        wait_for_subscriber(&publisher, &sender(TOPIC)).await;
        publisher
            .publish_topic(
                &sender(TOPIC),
                Payload::from_bytes(Bytes::from_static(b"tls-hello")),
                PublisherQoS::Standard,
                true,
            )
            .await
            .expect("publish over tls");

        assert_eq!(
            next_payload(&subscription, "the tls message").await,
            Bytes::from_static(b"tls-hello")
        );

        drop(router); // stop honezd
    }

    /// Negative path: a client that does NOT trust the router's CA (no
    /// `root_ca_certificate`, so honez falls back to system WebPKI roots, which
    /// do not include the private `minica` CA) cannot open a session: a client
    /// session opens only through a link to its router, and the TLS handshake
    /// of that link fails. Proves cert validation is actually enforced (not
    /// bypassed).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_tls_client_that_does_not_trust_the_router_ca_does_not_open() {
        let _lock = HONEZ_SERIAL.lock().await;
        let certs = write_certs();
        let (router, port) = start_tls_router(&certs).await;

        // A trusting client opens: the router serves TLS, so the refused open
        // below is the untrusted CA's doing.
        drop(open_tls_client(port, &trusting_client_tls(&certs)).await);

        // Untrusted: no CA provided → WebPKI roots → the minica server cert is
        // not trusted → the TLS link to the router cannot be validated.
        let untrusted = TlsConfig {
            verify_name_on_connect: false,
            ..TlsConfig::default()
        };
        let mut subscriber =
            HonezAdapter::connect_to_tls("127.0.0.1", port, untrusted).expect("build adapter");
        subscriber
            .start_session()
            .await
            .expect_err("a client that does not trust the router's CA must not open a session");

        drop(router);
    }

    /// The payload `subscription` reads next, within [`RECV_TIMEOUT`].
    async fn next_payload(subscription: &Subscription, label: &str) -> Bytes {
        next_message(subscription, label).await.payload().to_bytes()
    }

    /// How long the inter-router link gets to come up and route, and how
    /// long a connection that the remote router refuses gets to end. A link
    /// that comes up does so in tens of milliseconds, and each router routes
    /// across it once it computed its routing trees, up to 100 ms later (or
    /// later on a loaded host). Only a failure reaches it.
    const LINK_TIMEOUT: Duration = Duration::from_secs(5);

    /// The federated topology: a *remote* router with `remote_tls`, and a
    /// *local* router (plaintext for its own nodes) that dials it with
    /// `upstream_tls`. `linked` is whether, within [`LINK_TIMEOUT`] each, the
    /// local router's link to the remote one was established and the local
    /// router routed across it (the signal the daemon itself waits on), and
    /// the trees of the remote router reached the local router.
    struct Federation {
        _remote: Messenger,
        remote_port: u16,
        _local: Messenger,
        local_port: u16,
        linked: bool,
    }

    async fn federate(remote_tls: TlsConfig, upstream_tls: TlsConfig) -> Federation {
        let remote_id = RouterId::generate();
        let (remote, remote_port) = start_router_as(
            HonezNetProtocol::Tls,
            Vec::new(),
            remote_tls,
            remote_id.clone(),
        )
        .await;
        let (local, local_port) = start_federated_router(remote_port, upstream_tls).await;
        let linked = local
            .router_links_probe()
            .expect("a federated router dials an upstream")
            .wait_established(LINK_TIMEOUT)
            .await
            && the_remote_trees_reach(local_port, &remote_id).await;
        Federation {
            _remote: remote,
            remote_port,
            _local: local,
            local_port,
            linked,
        }
    }

    /// Whether the trees of the remote router `remote_id` reach the local
    /// router at `local_port` within [`LINK_TIMEOUT`]. The link probe proves
    /// the routes of the local router only, and the remote router sends the
    /// messages of its clients to the local router along its own trees. It
    /// sends its admin queryable (`@/<remote zid>/**`) along those trees too,
    /// so a querier of a client of the local router on a key of that admin
    /// space matches once they reach the local router.
    async fn the_remote_trees_reach(local_port: u16, remote_id: &RouterId) -> bool {
        open_client("127.0.0.1", local_port, None)
            .await
            .wait_for_matching_queryable(&format!("@/{}/router", remote_id.as_str()), LINK_TIMEOUT)
            .await
            .expect("the matching status")
    }

    /// Publishes `payload` on `topic` into the REMOTE router over TLS with
    /// `publisher_tls`, and returns what a subscriber on the LOCAL router
    /// (attached over plaintext loopback) received within `RECV_TIMEOUT`.
    async fn relay(
        federation: &Federation,
        publisher_tls: &TlsConfig,
        topic: &str,
        payload: &'static [u8],
    ) -> Bytes {
        let ports = (federation.remote_port, federation.local_port);
        relay_between(ports, publisher_tls, topic, payload).await
    }

    /// [`relay`] from the remote router at `remote_port` to the local router
    /// at `local_port`.
    async fn relay_between(
        (remote_port, local_port): (u16, u16),
        publisher_tls: &TlsConfig,
        topic: &str,
        payload: &'static [u8],
    ) -> Bytes {
        let subscriber = open_peer("127.0.0.1", local_port, None).await;
        let subscription = subscriber
            .subscribe_topic(
                &receiver(topic),
                SubscriberQoS::Standard,
                TopicRetention::LiveOnly,
                TopicBuffer::Backpressure,
            )
            .await
            .expect("subscribe on the local router");

        let mut publisher = open_tls_client(remote_port, publisher_tls).await;
        // The subscription propagates local router -> (tls federation) ->
        // remote router -> publisher before the publish can reach it.
        wait_for_subscriber(&publisher, &sender(topic)).await;
        publisher
            .publish_topic(
                &sender(topic),
                Payload::from_bytes(Bytes::from_static(payload)),
                PublisherQoS::Standard,
                true,
            )
            .await
            .expect("publish on the remote router");

        next_payload(&subscription, "the relayed message").await
    }

    /// The federated topology end-to-end: a *local* router (plaintext for its
    /// own nodes) federated over `tls/` to a *remote* router. A subscriber on
    /// the LOCAL router receives a message a publisher sends into the REMOTE
    /// router, proving the two honezd routers join one network (messages cross
    /// transparently) and that only the inter-router hop is TLS-encrypted. A
    /// plain client-to-router connection could not bridge the local router's
    /// nodes to the remote network.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn federated_routers_relay_across_the_tls_link() {
        let _lock = HONEZ_SERIAL.lock().await;
        let certs = write_certs();

        let federation = federate(
            TlsConfig::server(certs.cert.clone(), certs.key.clone()),
            trusting_client_tls(&certs),
        )
        .await;
        assert!(
            federation.linked,
            "the local router linked to the remote one"
        );

        let received = relay(
            &federation,
            &trusting_client_tls(&certs),
            "federation_round_trip",
            b"across-the-federation",
        )
        .await;
        assert_eq!(received, Bytes::from_static(b"across-the-federation"));
    }

    /// Across the federation: a publisher on the REMOTE router retains a
    /// message, and a subscriber that joins on the LOCAL router afterwards
    /// reads it, then a live one. A first subscription on the local router
    /// reads the retained message before the one under test joins, so the
    /// message is not in transit when it does.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn federated_routers_relay_a_retained_message_to_a_late_subscriber() {
        let _lock = HONEZ_SERIAL.lock().await;
        let certs = write_certs();
        let federation = federate(
            TlsConfig::server(certs.cert.clone(), certs.key.clone()),
            trusting_client_tls(&certs),
        )
        .await;
        assert!(
            federation.linked,
            "the local router linked to the remote one"
        );
        let retains_latest = TopicRetention::latest(1).expect("1 is in range");
        let topic = "federated_retention";

        let publisher_session =
            open_tls_client(federation.remote_port, &trusting_client_tls(&certs)).await;
        let publisher = MessengerPublisher::Honez(
            publisher_session
                .declare_topic_publisher(&sender(topic), PublisherQoS::Standard, retains_latest)
                .expect("declare the retaining publisher"),
        );
        publisher
            .publish(Bytes::from_static(b"retained"))
            .await
            .expect("publish on the remote router");

        let settling = open_peer("127.0.0.1", federation.local_port, None).await;
        let settled = settling
            .subscribe_topic(
                &receiver(topic),
                SubscriberQoS::Standard,
                retains_latest,
                TopicBuffer::Backpressure,
            )
            .await
            .expect("subscribe on the local router");
        assert_eq!(
            next_payload(&settled, "the retained message, across the link").await,
            Bytes::from_static(b"retained")
        );

        let subscriber = open_peer("127.0.0.1", federation.local_port, None).await;
        let subscription = subscriber
            .subscribe_topic(
                &receiver(topic),
                SubscriberQoS::Standard,
                retains_latest,
                TopicBuffer::Backpressure,
            )
            .await
            .expect("subscribe on the local router");
        assert_eq!(
            next_payload(&subscription, "the retained message").await,
            Bytes::from_static(b"retained")
        );
        publisher
            .publish(Bytes::from_static(b"live"))
            .await
            .expect("publish on the remote router");
        assert_eq!(
            next_payload(&subscription, "the live message").await,
            Bytes::from_static(b"live")
        );
    }

    /// Once the probe of the local router's links returns, the local router
    /// routes across the link: a call from a client session of the LOCAL
    /// router reaches a producer of a client session of the REMOTE router as
    /// soon as the calling session knows the producer, and its reply comes
    /// back. The local router routes the call along trees that it computes
    /// up to 100 ms after the link comes up, or later on a loaded host. It can
    /// learn the producer before that, because the remote router sends the
    /// producer along its own trees, so a call that waits for the producer
    /// alone can get a final reply and no reply.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_federation_routes_a_call_once_its_link_probe_returns_and_the_producer_is_known() {
        let _lock = HONEZ_SERIAL.lock().await;
        let certs = write_certs();
        let target = test_node_target("robot_arm");
        let producer_receiver = ServiceWireReceiver::new(
            "server_core",
            "server_inst",
            target.clone(),
            "ping",
            ServiceKind::Service,
        )
        .expect("valid receiver");
        let caller = ServiceWireSender::new(
            "caller_core",
            "caller_inst",
            Some(&ProducerRef::new("server_core", "server_inst")),
            target,
            "ping",
            ServiceKind::Service,
        )
        .expect("valid sender");

        let (_remote, remote_port) =
            start_router_with_tls(TlsConfig::server(certs.cert.clone(), certs.key.clone())).await;
        let producer = open_tls_client(remote_port, &trusting_client_tls(&certs)).await;
        let queryable = producer
            .listen_service(&producer_receiver)
            .await
            .expect("listen on the remote router");

        let (local, local_port) =
            start_federated_router(remote_port, trusting_client_tls(&certs)).await;
        assert!(
            local
                .router_links_probe()
                .expect("a federated router dials an upstream")
                .wait_established(LINK_TIMEOUT)
                .await,
            "the local router linked to the remote one"
        );

        let calling = open_client("127.0.0.1", local_port, None).await;
        wait_for_queryable(&calling, &producer_receiver).await;
        let mut replies = calling
            .call_service(
                &caller,
                Payload::from_bytes(Bytes::from_static(b"ping?")),
                ServiceQueryKind::UserRequest,
                Some(RECV_TIMEOUT),
            )
            .await
            .expect("call across the federation");
        let request = next_request(&queryable, "the call across the federation").await;
        assert_eq!(request.payload.to_bytes(), Bytes::from_static(b"ping?"));
        request
            .token
            .respond_response(Payload::from_bytes(Bytes::from_static(b"pong")))
            .await
            .expect("respond");
        let reply = tokio::time::timeout(RECV_TIMEOUT, replies.rx.recv())
            .await
            .expect("timed out waiting for the reply across the federation")
            .expect("the reply stream closed before the reply");
        assert_eq!(reply.message().payload(), &Bytes::from_static(b"pong"));
    }

    /// The probe of the local router's links reads only the admin space of
    /// the local router: it returns when the remote router refuses each
    /// admin-space query that comes over a TLS link. The admin space of the
    /// remote router is on, so the refusal is the only cause of no answer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_link_probe_returns_when_the_remote_router_refuses_admin_space_queries() {
        let _lock = HONEZ_SERIAL.lock().await;
        assert!(
            the_link_probe_returns_with_a_remote_router(&[
                ("adminspace/enabled", "true"),
                (
                    "access_control",
                    r#"{
                        enabled: true,
                        default_permission: "allow",
                        rules: [{
                            id: "admin_space",
                            messages: ["query", "declare_queryable", "reply"],
                            flows: ["ingress"],
                            permission: "deny",
                            key_exprs: ["@/**"],
                        }],
                        subjects: [{ id: "tls_links", link_protocols: ["tls"] }],
                        policies: [{ rules: ["admin_space"], subjects: ["tls_links"] }],
                    }"#,
                ),
            ])
            .await,
            "the probe must not need an answer from the remote router"
        );
    }

    /// The probe of the local router's links reads only the admin space of
    /// the local router: it returns when the remote router has its admin
    /// space off.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_link_probe_returns_when_the_remote_router_has_its_admin_space_off() {
        let _lock = HONEZ_SERIAL.lock().await;
        assert!(
            the_link_probe_returns_with_a_remote_router(&[("adminspace/enabled", "false")]).await,
            "the probe must not need the admin space of the remote router"
        );
    }

    /// Two routers that each pin the other in `connect`: the shape of two
    /// daemons that federate with each other. The first router starts while
    /// nothing serves the port of the second one, so its first dial fails and
    /// its connector dials again later. The second router dials the first one
    /// as it starts. So the link that the second router dialed usually makes
    /// the session of the two routers, and the first router has only that
    /// inbound link to the second one until its connector dials again. honez
    /// adds the link of that dial to the same session, and the probe of each
    /// router matches its configured endpoint against the link that it
    /// dialed, in either order of the dials.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_link_probes_of_two_routers_that_pin_each_other_return() {
        let _lock = HONEZ_SERIAL.lock().await;
        let certs = write_certs();
        let listening_and_trusting_tls = TlsConfig {
            root_ca_certificate: Some(certs.ca.clone()),
            verify_name_on_connect: false,
            ..TlsConfig::server(certs.cert.clone(), certs.key.clone())
        };
        // Held until the end: each router listens on its port.
        let (_first_port_holder, first_port) = hold_dead_loopback_port();
        let (_second_port_holder, second_port) = hold_dead_loopback_port();
        let first = start_router_on(
            first_port,
            HonezNetProtocol::Tls,
            vec![format!("tls/127.0.0.1:{second_port}")],
            listening_and_trusting_tls.clone(),
            RouterId::generate(),
        )
        .await;
        let second = start_router_on(
            second_port,
            HonezNetProtocol::Tls,
            vec![format!("tls/127.0.0.1:{first_port}")],
            listening_and_trusting_tls,
            RouterId::generate(),
        )
        .await;

        assert!(
            second
                .router_links_probe()
                .expect("the second router dials the first one")
                .wait_established(LINK_TIMEOUT)
                .await,
            "the second router linked to the first one"
        );
        // The connector of the first router dials again within its longest
        // retry period.
        let first_dials_again_within =
            LINK_TIMEOUT + Duration::from_millis(SESSION_RECONNECT_PERIOD_MAX_MS);
        assert!(
            first
                .router_links_probe()
                .expect("the first router dials the second one")
                .wait_established(first_dials_again_within)
                .await,
            "the first router linked to the second one over the link that it dialed"
        );
    }

    /// Federates a local `honezd` to a remote TLS router that runs in this
    /// process, from the config that pmi renders with `settings` (key and
    /// JSON5 value) on top, and returns whether the probe of the local
    /// router's links returns within [`LINK_TIMEOUT`]. A `honezd` of pmi
    /// always has its admin space on and no access control, so the remote
    /// router is not one.
    async fn the_link_probe_returns_with_a_remote_router(settings: &[(&str, &str)]) -> bool {
        let certs = write_certs();
        // Held until the end: the remote router below listens on the port.
        let (_remote_port_holder, remote_port) = hold_dead_loopback_port();
        let mut config = honez::Config::from_json5(&render_router_config(
            HonezNetProtocol::Tls,
            "127.0.0.1",
            remote_port,
            false,
            Vec::new(),
            Some(TlsConfig::server(certs.cert.clone(), certs.key.clone())),
            &RouterId::generate(),
        ))
        .expect("the rendered router config");
        for (key, value) in settings {
            config.insert_json5(key, value).expect("a router setting");
        }
        let _remote = honez::open(config).await.expect("open the remote router");
        let (local, _) = start_federated_router(remote_port, trusting_client_tls(&certs)).await;
        local
            .router_links_probe()
            .expect("a federated router dials an upstream")
            .wait_established(LINK_TIMEOUT)
            .await
    }

    /// The platform shape end-to-end: the remote router requires client
    /// certificates, and the local router federates to it presenting the
    /// identity a `TlsConfig::mtls_client` names. A message published into the
    /// remote router reaches a subscriber on the local one, proving the rendered
    /// `connect_certificate`/`connect_private_key`/`enable_mtls` keys are the
    /// ones honez reads and that the mutual handshake carries traffic.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn mtls_federated_routers_relay_across_the_link() {
        let _lock = HONEZ_SERIAL.lock().await;
        let certs = write_certs();

        let federation = federate(mtls_server_tls(&certs), identified_client_tls(&certs)).await;
        assert!(
            federation.linked,
            "the identified local router linked to the mTLS remote"
        );

        let received = relay(
            &federation,
            &identified_client_tls(&certs),
            "mtls_federation_round_trip",
            b"across-mtls",
        )
        .await;
        assert_eq!(received, Bytes::from_static(b"across-mtls"));
    }

    /// An instance of a project router: a router that requires a client
    /// certificate, on a port that stays held after the router stops.
    struct Instance {
        router: Messenger,
        id: RouterId,
        port: u16,
        _port_holder: tokio::net::TcpSocket,
    }

    async fn start_instance(certs: &Certs) -> Instance {
        let (port_holder, port) = hold_dead_loopback_port();
        let id = RouterId::generate();
        let router = start_router_on(
            port,
            HonezNetProtocol::Tls,
            Vec::new(),
            mtls_server_tls(certs),
            id.clone(),
        )
        .await;
        Instance {
            router,
            id,
            port,
            _port_holder: port_holder,
        }
    }

    /// The enrolled machine dials both instances of its project router. When
    /// either one stops, the machine stays connected through the other one,
    /// and traffic passes. The instances do not know each other here, so the
    /// traffic has no path but the direct link to the instance that stays.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_machine_stays_connected_when_either_router_instance_stops() {
        let _lock = HONEZ_SERIAL.lock().await;
        let certs = write_certs();
        let identity = identified_client_tls(&certs);
        for stopped_index in [0, 1] {
            let mut instances = vec![start_instance(&certs).await, start_instance(&certs).await];
            let ports: Vec<u16> = instances.iter().map(|instance| instance.port).collect();
            let (local, local_port) = start_router_federated_to(&ports, identity.clone()).await;
            assert!(
                local
                    .router_links_probe()
                    .expect("a federated router dials its upstreams")
                    .wait_established(LINK_TIMEOUT)
                    .await,
                "the machine linked to both instances"
            );

            let stopped = instances.remove(stopped_index);
            let stays = instances.remove(0);
            drop(stopped.router);

            assert!(
                the_remote_trees_reach(local_port, &stays.id).await,
                "the machine is connected through the instance that stays"
            );
            let received = relay_between(
                (stays.port, local_port),
                &identity,
                "instance_loss",
                b"through-the-other-instance",
            )
            .await;
            assert_eq!(received, Bytes::from_static(b"through-the-other-instance"));
        }
    }

    /// A machine that starts while one instance is down, first or last in its
    /// list, connects through the instance that is up.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_machine_that_starts_with_one_router_instance_down_connects_through_the_other() {
        let _lock = HONEZ_SERIAL.lock().await;
        let certs = write_certs();
        let identity = identified_client_tls(&certs);
        // Held until the end: nothing listens on this port.
        let (_down_holder, down_port) = hold_dead_loopback_port();
        for down_is_first in [true, false] {
            let up = start_instance(&certs).await;
            let ports = if down_is_first {
                [down_port, up.port]
            } else {
                [up.port, down_port]
            };
            let (_local, local_port) = start_router_federated_to(&ports, identity.clone()).await;
            assert!(
                the_remote_trees_reach(local_port, &up.id).await,
                "the machine is connected through the instance that is up, of {ports:?}"
            );
            let received = relay_between(
                (up.port, local_port),
                &identity,
                "start_with_one_instance",
                b"through-the-instance-that-is-up",
            )
            .await;
            assert_eq!(
                received,
                Bytes::from_static(b"through-the-instance-that-is-up")
            );
        }
    }

    /// Negative path for mutual TLS: a local router that trusts the remote CA
    /// but presents no identity is refused by a listener that requires one.
    /// The local router dials the remote router through [`relay_to`]. An
    /// established link keeps its connection open, so the end of the relayed
    /// connection is the refusal. An identified client proves that the remote
    /// router serves.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_router_requiring_client_certificates_rejects_an_identity_free_link() {
        let _lock = HONEZ_SERIAL.lock().await;
        let certs = write_certs();
        let (_remote, remote_port) = start_mtls_router(&certs).await;
        // The remote router serves identified clients, so the refusal below is
        // the missing identity's doing, not a router still starting.
        drop(open_tls_client(remote_port, &identified_client_tls(&certs)).await);

        let (relay_port, mut ended) = relay_to(remote_port).await;
        let (_local, _) = start_federated_router(relay_port, trusting_client_tls(&certs)).await;
        assert_eq!(
            tokio::time::timeout(LINK_TIMEOUT, ended.recv()).await,
            Ok(Some(())),
            "a router without a client certificate must not join an mTLS router"
        );
    }

    /// Listens on `127.0.0.1` and relays each connection that it accepts to a
    /// new connection to `target_port`. Returns the port of the relay, and a
    /// channel that gets `()` each time a relayed connection ends: both ends
    /// closed, or one end reset it. A connection that the relay cannot
    /// connect to `target_port` gives nothing on the channel.
    async fn relay_to(target_port: u16) -> (u16, tokio::sync::mpsc::UnboundedReceiver<()>) {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind the relay");
        let port = listener.local_addr().expect("the relay address").port();
        let (ends, ended) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((mut inbound, _)) = listener.accept().await {
                let ends = ends.clone();
                tokio::spawn(async move {
                    let Ok(mut outbound) =
                        tokio::net::TcpStream::connect(("127.0.0.1", target_port)).await
                    else {
                        return;
                    };
                    // An I/O error (a reset, for example) ends the connection too.
                    let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                    let _ = ends.send(());
                });
            }
        });
        (port, ended)
    }

    /// The daemon's link probe presents the same identity the router does, so
    /// against a listener that requires client certificates it completes the
    /// handshake exactly as the router would.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn probe_tls_reachable_presents_the_client_identity() {
        let _lock = HONEZ_SERIAL.lock().await;
        let certs = write_certs();
        let (remote, remote_port) = start_mtls_router(&certs).await;

        let tls = TlsConfig::mtls_client(
            certs.ca.clone(),
            ConnectIdentity {
                certificate: certs.client_cert.clone(),
                private_key: certs.client_key.clone(),
            },
        );
        // The server leaf's SAN is `localhost`, which is what the probe verifies
        // the name against (it always verifies), so dial by name.
        probe_tls_reachable("localhost", remote_port, &tls, Duration::from_secs(5))
            .await
            .expect("an identified probe completes the mutual handshake");

        let untrusted = TlsConfig::mtls_client(
            certs.client_cert.clone(),
            ConnectIdentity {
                certificate: certs.client_cert.clone(),
                private_key: certs.client_key.clone(),
            },
        );
        probe_tls_reachable("localhost", remote_port, &untrusted, Duration::from_secs(5))
            .await
            .expect_err("a probe that does not trust the router's CA fails the handshake");

        drop(remote);
    }

    /// The probe accepts the certificates that the router accepts. Of the two
    /// crypto providers of rustls, only `aws-lc-rs` has the curve P-521, so a
    /// chain on this curve shows whether the probe and the router use the same
    /// provider.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_router_and_the_probe_accept_a_p521_certificate_chain() {
        let _lock = HONEZ_SERIAL.lock().await;
        let certs = write_p521_certs();
        let upstream_tls = identified_client_tls(&certs);

        let federation = federate(mtls_server_tls(&certs), upstream_tls.clone()).await;
        assert!(federation.linked, "the routers link over the P-521 chain");

        probe_tls_reachable(
            "localhost",
            federation.remote_port,
            &upstream_tls,
            Duration::from_secs(5),
        )
        .await
        .expect("the probe accepts the P-521 chain");
    }
}
