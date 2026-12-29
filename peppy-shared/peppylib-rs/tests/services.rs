mod common;

use common::test_node_target;
use config::failure_kind::FailureKindName;
use peppylib::PeppyError;
use peppylib::messaging::{
    Failure, MessengerHandle, ProducerRef, SenderTarget, ServiceEndpoint, ServiceMessenger,
    ServiceTarget, SessionScope,
};
use peppylib::types::Payload;
use pmi::{HonezAdapter, Messenger, MessengerAdapter, MessengerBackend, MockAdapter};
use std::assert_matches;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, oneshot};
use tokio::task::JoinHandle;

/// Spawns the task that answers the next request `endpoint` receives with
/// `response`.
fn answer_next_request(mut endpoint: ServiceEndpoint, response: Payload) -> JoinHandle<()> {
    tokio::spawn(async move {
        endpoint
            .handle_next_request(async |_request| Ok(response))
            .await
            .expect("the endpoint answers its request");
    })
}

/// One service call from `client` to a listener that `server` declares: the
/// reply carries the response payload and the identity of the producer that
/// answered it.
async fn assert_one_service_round_trip(server: &MessengerHandle, client: &MessengerHandle) {
    let core_node = "test_core";
    let instance_id = "test_instance";
    let node_name = "test_node";
    let service_name = "test_service";
    let request_payload = Payload::from_static(b"Hello request");
    let response_payload = Payload::from_static(b"Hello response");

    let service = ServiceMessenger::listen(
        server,
        core_node,
        instance_id,
        test_node_target(node_name),
        service_name,
    )
    .await
    .expect("listen should succeed");

    // No settle sleep: a `poll` pinned to its producer re-issues a query that
    // finalizes with no reply, within its timeout, so it waits for the
    // listener's queryable to propagate rather than guessing a fixed delay.

    let handler = answer_next_request(service, response_payload.clone());

    let response = ServiceMessenger::poll(
        client,
        core_node,
        instance_id,
        test_node_target(node_name),
        service_name,
        ServiceTarget::Producer(&ProducerRef::new(core_node, instance_id)),
        request_payload,
        Duration::from_secs(2),
    )
    .await
    .expect("poll should succeed");

    handler.await.expect("handler task should not panic");

    assert_eq!(response.payload(), &response_payload);
    assert_eq!(response.instance_id(), instance_id);
    assert_eq!(response.core_node(), core_node);
}

/// A handler that answers with a failure gives its caller an error reply:
/// the failure kind and message reach the caller as `ServiceFailed`, and the
/// next request is served as usual.
#[tokio::test]
async fn a_failure_answer_reaches_the_caller_with_its_kind_and_message() {
    let (client, _messenger) = common::get_client_server().await;
    let handle = client.caller_handle;
    let (core_node, instance_id, service_name) = ("test_core", "test_instance", "find_cup");
    let expected = Failure::new(
        FailureKindName::parse("not_found").expect("a valid kind name"),
        "no red cup on the table",
    );
    let mut service = ServiceMessenger::listen(
        &handle,
        core_node,
        instance_id,
        test_node_target("test_node"),
        service_name,
    )
    .await
    .expect("listen should succeed");
    let answer = expected.clone();
    let handler = tokio::spawn(async move {
        service
            .handle_next_request(async |_request| Err(answer))
            .await
            .expect("the endpoint answers its first request");
        service
            .handle_next_request(async |request| Ok(request.message().payload()))
            .await
            .expect("the endpoint answers its second request");
    });
    let producer = ProducerRef::new(core_node, instance_id);
    let call = |request: &'static [u8]| {
        ServiceMessenger::poll(
            &handle,
            core_node,
            "caller",
            test_node_target("test_node"),
            service_name,
            ServiceTarget::Producer(&producer),
            Payload::from_static(request),
            Duration::from_secs(2),
        )
    };

    let error = call(b"first")
        .await
        .expect_err("the handler failed the request");
    assert_eq!(error.failure(), Some(&expected));
    match error {
        PeppyError::ServiceFailed {
            instance_id: failed_instance,
            service_name: failed_service,
            failure,
        } => {
            assert_eq!(failed_instance.as_deref(), Some(instance_id));
            assert_eq!(failed_service, service_name);
            assert_eq!(failure, expected);
        }
        other => panic!("expected the failure reply, got {other:?}"),
    }
    let reply = call(b"second").await.expect("the next request is served");
    assert_eq!(reply.payload_bytes().as_ref(), b"second");
    handler.await.expect("handler task should not panic");
}

/// The keyexpr of each queryable that the mock `session` declared, in order.
async fn queryable_declarations(session: &Mutex<Messenger>) -> Vec<String> {
    match &session.lock().await.adapter {
        MessengerAdapter::Mock(adapter) => adapter.queryable_declarations(),
        MessengerAdapter::Honez(_) => unreachable!("the session is a mock"),
    }
}

/// A call with no deadline gets no retry: the mock session ends a query that
/// no queryable receives at once, and the caller is unreachable. An endpoint
/// that answers its requests with `handle_requests` stays declared between
/// two requests, so a call sent right after the reply to the call before it
/// is answered, and the session declares the queryable of the service once.
/// When the endpoint is gone, the next call with no deadline is unreachable.
#[tokio::test]
async fn an_endpoint_that_handles_its_requests_answers_calls_with_no_deadline_back_to_back() {
    let mut messenger = Messenger::new(MessengerAdapter::Mock(MockAdapter::default()));
    messenger
        .start_session()
        .await
        .expect("the mock session starts");
    let session = Arc::new(Mutex::new(messenger));
    let handle = MessengerHandle::from_shared(Arc::clone(&session));
    let (core_node, instance_id, service_name) = ("test_core", "test_instance", "check_positions");
    let mut endpoint = ServiceMessenger::listen(
        &handle,
        core_node,
        instance_id,
        test_node_target("test_node"),
        service_name,
    )
    .await
    .expect("listen should succeed");
    let serving = tokio::spawn(async move {
        endpoint
            .handle_requests(async |request| Ok(request.message().payload()))
            .await
    });
    let producer = ProducerRef::new(core_node, instance_id);
    let call = |request: &'static [u8]| {
        ServiceMessenger::poll(
            &handle,
            core_node,
            "caller",
            test_node_target("test_node"),
            service_name,
            ServiceTarget::Producer(&producer),
            Payload::from_static(request),
            None::<Duration>,
        )
    };

    for request in [b"first".as_slice(), b"second"] {
        let reply = call(request)
            .await
            .expect("a call with no deadline is answered");
        assert_eq!(reply.payload_bytes().as_ref(), request);
    }
    let declarations = queryable_declarations(&session).await;
    assert_eq!(
        declarations
            .iter()
            .filter(|keyexpr| keyexpr.rsplit('/').next() == Some(service_name))
            .count(),
        1,
        "the service listens once for both requests: {declarations:?}"
    );

    serving.abort();
    let _ = serving.await;
    let error = call(b"third")
        .await
        .expect_err("no queryable receives the call");
    assert_matches!(
        error,
        PeppyError::ServiceUnreachable { .. },
        "a call with no deadline to a service that does not listen is unreachable: {error:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_messenger_communication() {
    let instance = HonezAdapter::start_router_ephemeral("127.0.0.1", None, pmi::DropWait::Deployed)
        .await
        .expect("failed to start honez router for test");
    let (host, port) = (instance.host.clone(), instance.port);

    let server_handle = MessengerHandle::connect(&host, port)
        .await
        .expect("failed to create server handle");
    let client_handle = MessengerHandle::connect(&host, port)
        .await
        .expect("failed to create client handle");

    assert_one_service_round_trip(&server_handle, &client_handle).await;
}

/// A single node exposes the *same* service name under two distinct contract
/// scopes (native + an implemented contract). The wire-path scoping must keep
/// them independently addressable: a caller targeting one scope must never see
/// responses from the other.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_contract_scoped_native_and_implemented_do_not_collide() {
    let instance = HonezAdapter::start_router_ephemeral("127.0.0.1", None, pmi::DropWait::Deployed)
        .await
        .expect("failed to start honez router for test");
    let (host, port) = (instance.host.clone(), instance.port);

    let core_node = "test_core";
    let instance_id = "test_instance";
    let node_name = "test_node";
    let service_name = "control";
    let contract_name = "camera";
    let contract_tag = "v1";

    let native_response = Payload::from_static(b"from_native");
    let contract_response = Payload::from_static(b"from_contract");

    let native_handle = MessengerHandle::connect(&host, port)
        .await
        .expect("failed to create native handle");
    let contract_handle = MessengerHandle::connect(&host, port)
        .await
        .expect("failed to create contract handle");
    let caller_handle = MessengerHandle::connect(&host, port)
        .await
        .expect("failed to create caller handle");

    let native_endpoint = ServiceMessenger::listen(
        &native_handle,
        core_node,
        instance_id,
        test_node_target(node_name),
        service_name,
    )
    .await
    .expect("native listen should succeed");

    let native_handler = answer_next_request(native_endpoint, native_response.clone());

    let contract_endpoint = ServiceMessenger::listen(
        &contract_handle,
        core_node,
        instance_id,
        SenderTarget::contract(contract_name, contract_tag)
            .expect("test target")
            .at("home".parse().expect("an endpoint")),
        service_name,
    )
    .await
    .expect("contract listen should succeed");

    let contract_handler = answer_next_request(contract_endpoint, contract_response.clone());

    // No settle sleep: both polls below self-retry on a cold-start miss within
    // their timeout until each scope's queryable propagates.

    // Poll the native scope and assert we get the native response.
    let from_native = ServiceMessenger::poll(
        &caller_handle,
        core_node,
        instance_id,
        test_node_target(node_name),
        service_name,
        ServiceTarget::Producer(&ProducerRef::new(core_node, instance_id)),
        Payload::from_static(b"ping_native"),
        Duration::from_secs(2),
    )
    .await
    .expect("native poll should succeed");
    assert_eq!(
        from_native.payload(),
        &native_response,
        "native scope must receive the native handler's response"
    );

    // Poll the contract scope and assert we get the contract response.
    let from_contract = ServiceMessenger::poll(
        &caller_handle,
        core_node,
        instance_id,
        SenderTarget::contract(contract_name, contract_tag).expect("test target"),
        service_name,
        ServiceTarget::Producer(
            &ProducerRef::new(core_node, instance_id).at("home".parse().expect("an endpoint")),
        ),
        Payload::from_static(b"ping_contract"),
        Duration::from_secs(2),
    )
    .await
    .expect("contract poll should succeed");
    assert_eq!(
        from_contract.payload(),
        &contract_response,
        "contract scope must receive the contract handler's response"
    );

    native_handler.await.expect("native handler task panicked");
    contract_handler
        .await
        .expect("contract handler task panicked");
}

/// Hyphens in `contract_tag` must be normalized to underscores at the wire-format
/// boundary, so a caller that passes `"v2-stable"` and a listener that passes
/// `"v2_stable"` end up on the same wire path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_contract_tag_hyphen_normalized() {
    let instance = HonezAdapter::start_router_ephemeral("127.0.0.1", None, pmi::DropWait::Deployed)
        .await
        .expect("failed to start honez router for test");
    let (host, port) = (instance.host.clone(), instance.port);

    let core_node = "test_core";
    let instance_id = "test_instance";
    let service_name = "control";
    let contract_name = "camera";

    let response_payload = Payload::from_static(b"ack");

    let server_handle = MessengerHandle::connect(&host, port)
        .await
        .expect("failed to create server handle");
    let client_handle = MessengerHandle::connect(&host, port)
        .await
        .expect("failed to create client handle");

    // Listener uses hyphen.
    let endpoint = ServiceMessenger::listen(
        &server_handle,
        core_node,
        instance_id,
        SenderTarget::contract(contract_name, "v2-stable")
            .expect("test target")
            .at("home".parse().expect("an endpoint")),
        service_name,
    )
    .await
    .expect("listen should succeed");

    let handler = answer_next_request(endpoint, response_payload.clone());

    // No settle sleep: the poll below self-retries on a cold-start miss within
    // its timeout until the listener's queryable propagates.

    // Caller uses underscore. Both should normalize to the same wire segment.
    let response = ServiceMessenger::poll(
        &client_handle,
        core_node,
        instance_id,
        SenderTarget::contract(contract_name, "v2_stable").expect("test target"),
        service_name,
        ServiceTarget::Producer(
            &ProducerRef::new(core_node, instance_id).at("home".parse().expect("an endpoint")),
        ),
        Payload::from_static(b"ping"),
        Duration::from_secs(2),
    )
    .await
    .expect("poll should succeed");

    handler.await.expect("handler task panicked");
    assert_eq!(response.payload(), &response_payload);
}

/// Discover-then-pin safety: when a consumer issues a wildcard
/// `ServiceMessenger::poll` (`target_instance_id` = None) against two producers
/// exposing the same `(name, tag)`, only the discovered producer must run its
/// user handler. The other receives only the discovery probe (filtered
/// server-side before the handler runs) and stays idle.
///
/// Without this property a state-changing service would execute on every
/// matching producer; for actions this would be a real-world safety hazard
/// (multiple robots executing the same goal). The wire layer alone cannot
/// give this guarantee (`QueryTarget::All` broadcasts the request), so it
/// is enforced by `ServiceMessenger::poll`'s discover-then-pin sequence.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn service_wildcard_poll_runs_handler_on_winner_only() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let instance = HonezAdapter::start_router_ephemeral("127.0.0.1", None, pmi::DropWait::Deployed)
        .await
        .expect("failed to start honez router for test");
    let (host, port) = (instance.host.clone(), instance.port);

    let producer_node_name = "manipulator";
    let service_name = "abort_safe";
    let producer_a_core = "producer_a_core";
    let producer_a_inst = "producer_a";
    let producer_b_core = "producer_b_core";
    let producer_b_inst = "producer_b";

    struct ProducerSpec {
        core: &'static str,
        inst: &'static str,
        node_name: &'static str,
        service_name: &'static str,
    }

    async fn spawn_producer(
        host: String,
        port: u16,
        spec: ProducerSpec,
        handler_count: Arc<AtomicUsize>,
        ready: oneshot::Sender<()>,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> JoinHandle<()> {
        let handle = MessengerHandle::connect(&host, port)
            .await
            .expect("connect");
        tokio::spawn(async move {
            let mut endpoint = ServiceMessenger::listen(
                &handle,
                spec.core,
                spec.inst,
                test_node_target(spec.node_name),
                spec.service_name,
            )
            .await
            .expect("listen should succeed");
            ready.send(()).expect("ready signal");

            // The winner handles the request; the loser only ever sees the
            // (server-filtered) discovery probe and is released by `shutdown`
            // once the winner has been serviced. An explicit signal rather than
            // a fixed timeout keeps the test deterministic regardless of how
            // long peer-mode discovery takes to settle.
            tokio::select! {
                res = endpoint.handle_next_request(|_req| {
                    let counter = Arc::clone(&handler_count);
                    async move {
                        counter.fetch_add(1, Ordering::SeqCst);
                        Ok(Payload::from(spec.inst.as_bytes().to_vec()))
                    }
                }) => {
                    let _ = res;
                }
                _ = shutdown.changed() => {}
            }
        })
    }

    let handler_a = Arc::new(AtomicUsize::new(0));
    let handler_b = Arc::new(AtomicUsize::new(0));
    let (ready_a_tx, ready_a_rx) = oneshot::channel();
    let (ready_b_tx, ready_b_rx) = oneshot::channel();
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

    let task_a = spawn_producer(
        host.clone(),
        port,
        ProducerSpec {
            core: producer_a_core,
            inst: producer_a_inst,
            node_name: producer_node_name,
            service_name,
        },
        Arc::clone(&handler_a),
        ready_a_tx,
        shutdown_rx.clone(),
    )
    .await;
    let task_b = spawn_producer(
        host.clone(),
        port,
        ProducerSpec {
            core: producer_b_core,
            inst: producer_b_inst,
            node_name: producer_node_name,
            service_name,
        },
        Arc::clone(&handler_b),
        ready_b_tx,
        shutdown_rx,
    )
    .await;

    ready_a_rx.await.expect("producer A ready");
    ready_b_rx.await.expect("producer B ready");

    let caller_handle = MessengerHandle::connect(&host, port)
        .await
        .expect("caller connect");

    // poll performs a wildcard discover-then-pin internally. In peer mode
    // discover_producer re-probes within its budget until the producers'
    // queryables propagate to this freshly-connected caller, so no external
    // readiness gate is needed: this exercises that cold-start retry directly.
    let response = ServiceMessenger::poll(
        &caller_handle,
        "caller_core",
        "caller_inst",
        test_node_target(producer_node_name),
        service_name,
        ServiceTarget::Any, // wildcard target producer
        Payload::from_static(b"go"),
        Duration::from_secs(5),
    )
    .await
    .expect("wildcard poll should succeed");

    // Winner has been serviced; release the loser from its request wait.
    shutdown_tx.send(true).expect("signal producers to stop");

    let winner_inst = response.instance_id().to_string();
    assert!(
        winner_inst == producer_a_inst || winner_inst == producer_b_inst,
        "response identity must come from one of the producers, got {winner_inst:?}",
    );

    task_a.await.expect("producer A task panicked");
    task_b.await.expect("producer B task panicked");

    let (winner_count, loser_count) = if winner_inst == producer_a_inst {
        (
            handler_a.load(Ordering::SeqCst),
            handler_b.load(Ordering::SeqCst),
        )
    } else {
        (
            handler_b.load(Ordering::SeqCst),
            handler_a.load(Ordering::SeqCst),
        )
    };
    assert_eq!(
        winner_count, 1,
        "winning producer ({winner_inst}) should run its user handler exactly once",
    );
    assert_eq!(
        loser_count, 0,
        "losing producer must NOT run its user handler — discovery pins to the winner first",
    );
}

/// Namespace-scoped sessions are pure clients: no listener and no gossip
/// discovery, every message relayed through the router. Two such sessions
/// must still round-trip a service call end to end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn namespace_scoped_client_sessions_round_trip_via_router() {
    let instance = HonezAdapter::start_router_ephemeral("127.0.0.1", None, pmi::DropWait::Deployed)
        .await
        .expect("failed to start honez router for test");
    let (host, port) = (instance.host.clone(), instance.port);

    let namespace =
        config::namespace::Namespace::parse("client-mode-workspace").expect("valid namespace");

    let server_handle = MessengerHandle::connect(&host, port)
        .scope(SessionScope::Namespace(namespace.clone()))
        .await
        .expect("failed to create server handle");
    let client_handle = MessengerHandle::connect(&host, port)
        .scope(SessionScope::Namespace(namespace))
        .await
        .expect("failed to create client handle");

    assert_one_service_round_trip(&server_handle, &client_handle).await;
}
