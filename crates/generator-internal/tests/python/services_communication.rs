use crate::helpers::{
    CapturedChild, ConsumerExposerOutput, DEFAULT_WAIT_TIMEOUT, SOLE_CONSUMER_INSTANCE_ID,
    SOLE_EXPOSER_INSTANCE_ID, STUB_PYTHON_NODE_CONFIG, ServicePair, TEST_CORE_NODE,
    assert_exited_successfully, bind_slot, generate_node_project, init_python_project_venv,
    init_python_user_node, native_dep, python_consumer_stub_node_config, save_runtime_config,
    shut_down_test_node, spawn_python_run, test_node_runtime_config, test_node_target,
    test_wait_context, wait_for_child, wait_for_health_service_reachable_or_exit,
    wait_for_service_reachable_or_exit,
};
use config::consts::RUNTIME_CONFIG_VAR_NAME;
use generator::LanguageGenerator;
use peppylib::ServiceMessenger;
use peppylib::messaging::{ProducerRef, ServiceTarget};
use peppylib::types::Payload;
use std::{fs, time::Duration};
use tempfile::TempDir;

// --- Common test constants
const CONSUMER_NODE_NAME: &str = "consumer_node";
const CONSUMER_INSTANCE_ID: &str = "consumer_instance";
const UVC_CAMERA_NODE_NAME: &str = "uvc_camera";

/// Runs one consumer of `service` against its one exposer. The consumer's
/// `uvc_camera` slot is bound to the exposer, the exposer starts first, and
/// both nodes are shut down once the consumer printed
/// `expected_consumer_log`. Returns what the two nodes printed; both exited
/// successfully.
async fn run_single_exposer_service_flow(
    topology: crate::helpers::LocalNodesTopology,
    service: ServicePair,
    consumer_main: &str,
    exposer_main: &str,
    expected_consumer_log: &str,
) -> ConsumerExposerOutput {
    let instance =
        pmi::HonezAdapter::start_router_ephemeral("127.0.0.1", None, pmi::DropWait::Deployed)
            .await
            .expect("failed to start honez router for test");
    let (router_host, router_port) = (instance.host.clone(), instance.port);

    // --- Consumer (client) project
    let temp_dir_consumer = TempDir::new_in(config_test_support::test_tmp_root()).unwrap();
    let user_node_consumer = generate_node_project::<generator::PythonGenerator>(
        &temp_dir_consumer,
        &python_consumer_stub_node_config("uvc_camera", "v1", "uvc_camera"),
        |generator| {
            generator
                .add_consumed_service(
                    &service.consumed,
                    &service.request_format,
                    &service.response_format,
                    &native_dep("uvc_camera", "v1", "uvc_camera"),
                )
                .unwrap();
        },
    );
    let consumer_runtime_config = test_node_runtime_config(
        &router_host,
        router_port,
        CONSUMER_NODE_NAME,
        SOLE_CONSUMER_INSTANCE_ID,
    );
    let consumer_runtime_config = bind_slot(
        consumer_runtime_config,
        "uvc_camera",
        TEST_CORE_NODE,
        SOLE_EXPOSER_INSTANCE_ID,
    );
    let consumer_runtime_config = crate::helpers::apply_topology(consumer_runtime_config, topology);
    let consumer_runtime_config_str =
        save_runtime_config(&consumer_runtime_config, temp_dir_consumer.path());
    init_python_user_node(&user_node_consumer);
    fs::write(user_node_consumer.join("main.py"), consumer_main)
        .expect("failed to write consumer main.py");

    // --- Exposer (server) project
    let temp_dir_exposer = TempDir::new_in(config_test_support::test_tmp_root()).unwrap();
    let user_node_exposer = generate_node_project::<generator::PythonGenerator>(
        &temp_dir_exposer,
        STUB_PYTHON_NODE_CONFIG,
        |generator| {
            generator
                .add_exposed_service(&service.exposed, None)
                .unwrap();
        },
    );
    let exposer_runtime_config = test_node_runtime_config(
        &router_host,
        router_port,
        UVC_CAMERA_NODE_NAME,
        SOLE_EXPOSER_INSTANCE_ID,
    );
    let exposer_runtime_config = crate::helpers::apply_topology(exposer_runtime_config, topology);
    let exposer_runtime_config_str =
        save_runtime_config(&exposer_runtime_config, temp_dir_exposer.path());
    init_python_user_node(&user_node_exposer);
    fs::write(user_node_exposer.join("main.py"), exposer_main)
        .expect("failed to write exposer main.py");

    init_python_project_venv(&user_node_consumer);
    init_python_project_venv(&user_node_exposer);

    let messenger = peppylib::MessengerHandle::connect(&router_host, router_port)
        .await
        .expect("failed to create messenger for test control");
    let ctx = test_wait_context(&messenger);

    // Spawn exposer first so it's ready to handle requests
    let mut exposer_child = spawn_python_run(
        &user_node_exposer,
        &[(RUNTIME_CONFIG_VAR_NAME, &exposer_runtime_config_str)],
    );

    wait_for_service_reachable_or_exit(
        &ctx,
        UVC_CAMERA_NODE_NAME,
        &service.exposed.name,
        Some(SOLE_EXPOSER_INSTANCE_ID),
        &mut exposer_child,
        &user_node_exposer,
        DEFAULT_WAIT_TIMEOUT,
    )
    .await;

    let mut consumer = CapturedChild::new(spawn_python_run(
        &user_node_consumer,
        &[(RUNTIME_CONFIG_VAR_NAME, &consumer_runtime_config_str)],
    ));

    wait_for_health_service_reachable_or_exit(
        &ctx,
        CONSUMER_NODE_NAME,
        SOLE_CONSUMER_INSTANCE_ID,
        &mut consumer.child,
        &user_node_consumer,
        DEFAULT_WAIT_TIMEOUT,
    )
    .await;
    wait_for_health_service_reachable_or_exit(
        &ctx,
        UVC_CAMERA_NODE_NAME,
        SOLE_EXPOSER_INSTANCE_ID,
        &mut exposer_child,
        &user_node_exposer,
        DEFAULT_WAIT_TIMEOUT,
    )
    .await;

    // Consumer's poll runs as a background task created in `setup`. Wait
    // for the result line to appear in its stdout before sending shutdown,
    // otherwise the event loop can stop mid-poll and the print is lost.
    consumer.wait_for_stdout_contains(
        expected_consumer_log,
        Duration::from_secs(10),
        &user_node_consumer,
    );

    shut_down_test_node(&messenger, CONSUMER_NODE_NAME, SOLE_CONSUMER_INSTANCE_ID).await;
    shut_down_test_node(&messenger, UVC_CAMERA_NODE_NAME, SOLE_EXPOSER_INSTANCE_ID).await;

    let consumer_output = consumer.wait(Some(Duration::from_secs(10)), &user_node_consumer);
    let exposer_output = wait_for_child(
        &mut exposer_child,
        Some(Duration::from_secs(10)),
        &user_node_exposer,
    );
    let (consumer_stdout, consumer_stderr) =
        assert_exited_successfully("consumer process", &consumer_output);
    let (exposer_stdout, exposer_stderr) =
        assert_exited_successfully("exposer process", &exposer_output);
    ConsumerExposerOutput {
        consumer_stdout,
        consumer_stderr,
        exposer_stdout,
        exposer_stderr,
    }
}

#[rstest::rstest]
#[case::peer(crate::helpers::LocalNodesTopology::Peer)]
#[case::router(crate::helpers::LocalNodesTopology::Router)]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn services_communication_no_target_instance_id(
    #[case] topology: crate::helpers::LocalNodesTopology,
) {
    let service = ServicePair::enable_camera();
    let consumer_main = r#"
import asyncio
from peppygen import NodeBuilder
from peppygen.consumed_services.uvc_camera import enable_camera as uvc_camera_enable_camera

async def poll_service(node_runner):
    request = uvc_camera_enable_camera.Request(enable=True)
    camera = uvc_camera_enable_camera.bound_producer(node_runner)
    response = await uvc_camera_enable_camera.poll(node_runner, camera, request, 5.0)
    error_msg = response.data.error_msg if response.data.error_msg is not None else "<none>"
    print(
        f"enable_camera result: service_id={response.instance_id} enabled={response.data.enabled} error={error_msg}",
        flush=True,
    )

async def setup(parameters, node_runner) -> list[asyncio.Task]:
    return [asyncio.create_task(poll_service(node_runner))]

def main():
    NodeBuilder().run(setup)

if __name__ == "__main__":
    main()
"#;
    let exposer_main = r#"
import asyncio
from peppygen import NodeBuilder
from peppygen.exposed_services import enable_camera

async def serve_requests(node_runner):
    def handler(request):
        print(
            f"received enable_camera request from {request.instance_id}: enable = {request.data.enable}",
            flush=True,
        )
        return enable_camera.Response(
            enabled=request.data.enable,
            error_msg="handled",
        )
    await enable_camera.handle_requests(node_runner, handler)

async def setup(parameters, node_runner) -> list[asyncio.Task]:
    return [asyncio.create_task(serve_requests(node_runner))]

def main():
    NodeBuilder().run(setup)

if __name__ == "__main__":
    main()
"#;
    let expected_consumer_log = format!(
        "enable_camera result: service_id={SOLE_EXPOSER_INSTANCE_ID} enabled=True error=handled"
    );
    let ConsumerExposerOutput {
        consumer_stdout,
        consumer_stderr,
        exposer_stdout,
        exposer_stderr,
    } = run_single_exposer_service_flow(
        topology,
        service,
        consumer_main,
        exposer_main,
        &expected_consumer_log,
    )
    .await;

    // `wait_for_stdout_contains` in the flow already proved the line was
    // printed, but we re-assert here so the failure points at the right
    // location if the captured-output flow ever regresses.
    assert!(
        consumer_stdout.contains(&expected_consumer_log),
        "consumer did not receive expected service response (expected log: {expected_consumer_log}).\nstdout:\n{consumer_stdout}\nstderr:\n{consumer_stderr}"
    );

    let expected_request_log =
        format!("received enable_camera request from {SOLE_CONSUMER_INSTANCE_ID}: enable = True");
    assert!(
        exposer_stdout.contains(&expected_request_log),
        "exposer did not process the enable_camera request.\nstdout:\n{exposer_stdout}\nstderr:\n{exposer_stderr}"
    );
}

/// The optional scalars of the codec fixture cross the wire between a
/// generated Python consumer and a generated Python exposer that echoes
/// them, at the root, in a nested object, in the object items of an array,
/// in an optional object and in the object items of an array that an
/// optional object holds: a present value comes back as itself, a present
/// zero as `0`, `0.0` or `False`, and an absent one as `None`, each of the
/// type it was sent as. Runs the peer topology only.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn services_communication_carries_optional_scalars_present_zero_and_absent() {
    let consumer_main = r#"
import asyncio
from peppygen import NodeBuilder
from peppygen.consumed_services.uvc_camera import echo_optional_scalars as echo

SCALARS = {
    "present": dict(
        flag=True, tiny=255, small=65535, medium=4294967295, big=18446744073709551615,
        tiny_signed=-128, small_signed=-32768, medium_signed=-2147483648,
        big_signed=-9223372036854775808, ratio=1.5, precise=-2.25,
    ),
    "zero": dict(
        flag=False, tiny=0, small=0, medium=0, big=0, tiny_signed=0, small_signed=0,
        medium_signed=0, big_signed=0, ratio=0.0, precise=0.0,
    ),
    "absent": dict(
        flag=None, tiny=None, small=None, medium=None, big=None, tiny_signed=None,
        small_signed=None, medium_signed=None, big_signed=None, ratio=None, precise=None,
    ),
}
NESTED = {"present": (0.5, True, 3), "zero": (0.0, False, 0), "absent": (None, None, None)}


def request(case):
    yaw, armed, attempts = NESTED[case]
    return echo.Request(
        label=case,
        **SCALARS[case],
        pose=echo.RequestPose(
            x_m=1.0, yaw=yaw, armed=armed,
            optional_bool=echo.RequestPoseOptionalBool(value=True),
        ),
        samples=[echo.RequestSamplesItem(value=0.5, attempts=attempts)],
        maybe_pose=echo.RequestMaybePose(yaw=yaw, armed=armed),
        maybe_track=echo.RequestMaybeTrack(
            points=[echo.RequestMaybeTrackPointsItem(x_m=0.0, attempts=attempts)]
        ),
        optional_float64=echo.RequestOptionalFloat64(value=1.5),
    )


def same(got, sent, where):
    if sent is None or isinstance(sent, bool):
        assert got is sent, (where, got, sent)
    else:
        assert got == sent and type(got) is type(sent), (where, got, sent)


def check(case, data):
    same(data.label, case, "label")
    for name, sent in SCALARS[case].items():
        same(getattr(data, name), sent, name)
    yaw, armed, attempts = NESTED[case]
    same(data.pose.x_m, 1.0, "pose.x_m")
    same(data.pose.optional_bool.value, True, "pose.optional_bool.value")
    same(data.pose.yaw, yaw, "pose.yaw")
    same(data.pose.armed, armed, "pose.armed")
    same(data.samples[0].value, 0.5, "samples[0].value")
    same(data.samples[0].attempts, attempts, "samples[0].attempts")
    same(data.maybe_pose.yaw, yaw, "maybe_pose.yaw")
    same(data.maybe_pose.armed, armed, "maybe_pose.armed")
    same(data.maybe_track.points[0].x_m, 0.0, "maybe_track.points[0].x_m")
    same(data.maybe_track.points[0].attempts, attempts, "maybe_track.points[0].attempts")
    same(data.optional_float64.value, 1.5, "optional_float64.value")


async def poll_service(node_runner):
    camera = echo.bound_producer(node_runner)
    for case in ("present", "zero", "absent"):
        response = await echo.poll(node_runner, camera, request(case), 5.0)
        check(case, response.data)
        print(f"optional scalars {case}: ok", flush=True)


async def setup(parameters, node_runner) -> list[asyncio.Task]:
    return [asyncio.create_task(poll_service(node_runner))]


def main():
    NodeBuilder().run(setup)


if __name__ == "__main__":
    main()
"#;
    let exposer_main = r#"
import asyncio
from peppygen import NodeBuilder
from peppygen.exposed_services import echo_optional_scalars as echo

SCALARS = (
    "flag", "tiny", "small", "medium", "big", "tiny_signed", "small_signed",
    "medium_signed", "big_signed", "ratio", "precise",
)


def respond(data):
    return echo.Response(
        label=data.label,
        **{name: getattr(data, name) for name in SCALARS},
        pose=echo.ResponsePose(
            x_m=data.pose.x_m, yaw=data.pose.yaw, armed=data.pose.armed,
            optional_bool=echo.ResponsePoseOptionalBool(value=data.pose.optional_bool.value),
        ),
        samples=[
            echo.ResponseSamplesItem(value=sample.value, attempts=sample.attempts)
            for sample in data.samples
        ],
        maybe_pose=None if data.maybe_pose is None else echo.ResponseMaybePose(
            yaw=data.maybe_pose.yaw, armed=data.maybe_pose.armed,
        ),
        maybe_track=None if data.maybe_track is None else echo.ResponseMaybeTrack(
            points=[
                echo.ResponseMaybeTrackPointsItem(x_m=point.x_m, attempts=point.attempts)
                for point in data.maybe_track.points
            ]
        ),
        optional_float64=echo.ResponseOptionalFloat64(value=data.optional_float64.value),
    )


async def serve_requests(node_runner):
    await echo.handle_requests(node_runner, lambda request: respond(request.data))


async def setup(parameters, node_runner) -> list[asyncio.Task]:
    return [asyncio.create_task(serve_requests(node_runner))]


def main():
    NodeBuilder().run(setup)


if __name__ == "__main__":
    main()
"#;
    let ConsumerExposerOutput {
        consumer_stdout,
        consumer_stderr,
        ..
    } = run_single_exposer_service_flow(
        crate::helpers::LocalNodesTopology::Peer,
        ServicePair::echo_optional_scalars(),
        consumer_main,
        exposer_main,
        "optional scalars absent: ok",
    )
    .await;
    for case in ["present", "zero", "absent"] {
        assert!(
            consumer_stdout.contains(&format!("optional scalars {case}: ok")),
            "the consumer did not check the `{case}` echo.\nstdout:\n{consumer_stdout}\nstderr:\n{consumer_stderr}"
        );
    }
}

/// A handler gives an error reply by raising or returning a failure: the
/// caller's `poll` raises the typed `Failure` of its own member, a
/// `peppylib.FailureError`, with the kind and the message. The requests get,
/// in order: a raised `Failure` of the service, a returned one, a returned
/// `peppylib.FailureError` of a kind that the service declares, a returned
/// one of a kind that it does not declare (`attempt_failed`, with the
/// message of the handler), and a `Failure` whose message is not a `str`
/// (`attempt_failed`, with the `TypeError` of its constructor). Runs the
/// peer topology only.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn services_communication_error_reply_reaches_the_caller_typed() {
    let service = ServicePair::enable_camera();
    let consumer_main = r#"
import asyncio
import peppylib
from peppygen import NodeBuilder
from peppygen.consumed_services.uvc_camera import enable_camera as uvc_camera_enable_camera

ATTEMPTS = ("raised", "returned", "returned_foreign", "returned_undeclared", "message_not_a_str")

async def poll_service(node_runner):
    camera = uvc_camera_enable_camera.bound_producer(node_runner)
    for attempt in ATTEMPTS:
        request = uvc_camera_enable_camera.Request(enable=True)
        try:
            await uvc_camera_enable_camera.poll(node_runner, camera, request, 5.0)
        except uvc_camera_enable_camera.Failure as failure:
            assert isinstance(failure, peppylib.FailureError)
            print(f"{attempt} error reply kind={failure.kind.value} message={failure.message}", flush=True)
        else:
            print(f"{attempt} success", flush=True)

async def setup(parameters, node_runner) -> list[asyncio.Task]:
    return [asyncio.create_task(poll_service(node_runner))]

def main():
    NodeBuilder().run(setup)

if __name__ == "__main__":
    main()
"#;
    let exposer_main = r#"
import asyncio
import peppylib
from peppygen import NodeBuilder
from peppygen.exposed_services import enable_camera

async def serve_requests(node_runner):
    def raising_handler(request):
        raise enable_camera.Failure(enable_camera.FailureKind.PRECONDITION_FAILED, "the lens cap is on")

    def returning_handler(request):
        return enable_camera.Failure(enable_camera.FailureKind.PRECONDITION_FAILED, "the lens cap is on")

    def returning_foreign_handler(request):
        return peppylib.FailureError("resource_unavailable", "the camera is unplugged")

    def returning_undeclared_handler(request):
        return peppylib.FailureError("lens_covered", "tape on the lens")

    def message_not_a_str_handler(request):
        raise enable_camera.Failure(enable_camera.FailureKind.TIMEOUT, TimeoutError("the shutter is stuck"))

    handlers = iter(
        (
            raising_handler,
            returning_handler,
            returning_foreign_handler,
            returning_undeclared_handler,
            message_not_a_str_handler,
        )
    )

    def handler(request):
        return next(handlers)(request)

    await enable_camera.handle_requests(node_runner, handler)

async def setup(parameters, node_runner) -> list[asyncio.Task]:
    return [asyncio.create_task(serve_requests(node_runner))]

def main():
    NodeBuilder().run(setup)

if __name__ == "__main__":
    main()
"#;
    let expected_consumer_log = "message_not_a_str error reply kind=attempt_failed message=TypeError: the message of a failure of enable_camera is a str, not TimeoutError";
    let ConsumerExposerOutput {
        consumer_stdout,
        consumer_stderr,
        exposer_stdout,
        exposer_stderr,
    } = run_single_exposer_service_flow(
        crate::helpers::LocalNodesTopology::Peer,
        service,
        consumer_main,
        exposer_main,
        expected_consumer_log,
    )
    .await;
    let replies: Vec<&str> = consumer_stdout
        .lines()
        .filter(|line| line.contains(" error reply ") || line.ends_with(" success"))
        .collect();
    assert_eq!(
        replies,
        [
            "raised error reply kind=precondition_failed message=the lens cap is on",
            "returned error reply kind=precondition_failed message=the lens cap is on",
            "returned_foreign error reply kind=resource_unavailable message=the camera is unplugged",
            "returned_undeclared error reply kind=attempt_failed message=ValueError: 'lens_covered' is not a failure kind of enable_camera (message: 'tape on the lens')",
            expected_consumer_log,
        ],
        "consumer did not read each error reply typed, in order.\nstdout:\n{consumer_stdout}\nstderr:\n{consumer_stderr}\nexposer stdout:\n{exposer_stdout}\nexposer stderr:\n{exposer_stderr}"
    );
}

/// A call with no deadline gets no retry: when no queryable of the exposer
/// receives it, the caller is unreachable at once. The exposer listens once
/// with `handle_requests`, so the two calls with no deadline of the test, the
/// second sent right after the first reply, are both answered. Runs the peer
/// topology only.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn services_communication_answers_calls_with_no_deadline_back_to_back() {
    let instance =
        pmi::HonezAdapter::start_router_ephemeral("127.0.0.1", None, pmi::DropWait::Deployed)
            .await
            .expect("failed to start honez router for test");
    let (router_host, router_port) = (instance.host.clone(), instance.port);
    let service = ServicePair::get_system_status();

    let temp_dir_exposer = TempDir::new_in(config_test_support::test_tmp_root()).unwrap();
    let user_node_exposer = generate_node_project::<generator::PythonGenerator>(
        &temp_dir_exposer,
        STUB_PYTHON_NODE_CONFIG,
        |generator| {
            generator
                .add_exposed_service(&service.exposed, None)
                .unwrap();
        },
    );
    let exposer_runtime_config = test_node_runtime_config(
        &router_host,
        router_port,
        UVC_CAMERA_NODE_NAME,
        SOLE_EXPOSER_INSTANCE_ID,
    );
    let exposer_runtime_config = crate::helpers::apply_topology(
        exposer_runtime_config,
        crate::helpers::LocalNodesTopology::Peer,
    );
    let exposer_runtime_config_str =
        save_runtime_config(&exposer_runtime_config, temp_dir_exposer.path());
    init_python_user_node(&user_node_exposer);
    let exposer_main = r#"
import asyncio
from peppygen import NodeBuilder
from peppygen.exposed_services import get_system_status

async def serve_requests(node_runner):
    def handler(request):
        print(f"received get_system_status request from {request.instance_id}", flush=True)
        return get_system_status.Response(healthy=True)
    await get_system_status.handle_requests(node_runner, handler)

async def setup(parameters, node_runner) -> list[asyncio.Task]:
    return [asyncio.create_task(serve_requests(node_runner))]

def main():
    NodeBuilder().run(setup)

if __name__ == "__main__":
    main()
"#;
    fs::write(user_node_exposer.join("main.py"), exposer_main)
        .expect("failed to write exposer main.py");
    init_python_project_venv(&user_node_exposer);

    let messenger = peppylib::MessengerHandle::connect(&router_host, router_port)
        .await
        .expect("failed to create messenger for test control");
    let ctx = test_wait_context(&messenger);
    let mut exposer_child = spawn_python_run(
        &user_node_exposer,
        &[(RUNTIME_CONFIG_VAR_NAME, &exposer_runtime_config_str)],
    );
    wait_for_service_reachable_or_exit(
        &ctx,
        UVC_CAMERA_NODE_NAME,
        &service.exposed.name,
        Some(SOLE_EXPOSER_INSTANCE_ID),
        &mut exposer_child,
        &user_node_exposer,
        DEFAULT_WAIT_TIMEOUT,
    )
    .await;

    let producer = ProducerRef::new(TEST_CORE_NODE, SOLE_EXPOSER_INSTANCE_ID);
    for call in ["first", "second"] {
        let reply = tokio::time::timeout(
            DEFAULT_WAIT_TIMEOUT,
            ServiceMessenger::poll(
                &messenger,
                TEST_CORE_NODE,
                CONSUMER_INSTANCE_ID,
                test_node_target(UVC_CAMERA_NODE_NAME),
                &service.exposed.name,
                ServiceTarget::Producer(&producer),
                Payload::new(),
                None::<Duration>,
            ),
        )
        .await
        .unwrap_or_else(|_| panic!("the {call} call did not end within {DEFAULT_WAIT_TIMEOUT:?}"));
        reply.unwrap_or_else(|error| {
            panic!("the {call} call with no deadline is answered: {error:?}")
        });
    }

    shut_down_test_node(&messenger, UVC_CAMERA_NODE_NAME, SOLE_EXPOSER_INSTANCE_ID).await;
    let exposer_output = wait_for_child(
        &mut exposer_child,
        Some(Duration::from_secs(10)),
        &user_node_exposer,
    );
    let (exposer_stdout, exposer_stderr) =
        assert_exited_successfully("exposer process", &exposer_output);
    let expected_request_log =
        format!("received get_system_status request from {CONSUMER_INSTANCE_ID}");
    assert_eq!(
        exposer_stdout
            .lines()
            .filter(|line| line.trim_end() == expected_request_log)
            .count(),
        2,
        "exposer did not answer both calls.\nstdout:\n{exposer_stdout}\nstderr:\n{exposer_stderr}"
    );
}

#[rstest::rstest]
#[case::peer(crate::helpers::LocalNodesTopology::Peer)]
#[case::router(crate::helpers::LocalNodesTopology::Router)]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn services_communication_exposed_service_without_request_body(
    #[case] topology: crate::helpers::LocalNodesTopology,
) {
    let service = ServicePair::get_system_status();
    let consumer_main = r#"
import asyncio
from peppygen import NodeBuilder
from peppygen.consumed_services.uvc_camera import get_system_status as uvc_camera_get_system_status

async def poll_service(node_runner):
    camera = uvc_camera_get_system_status.bound_producer(node_runner)
    response = await uvc_camera_get_system_status.poll(node_runner, camera, 5.0)
    print(
        f"get_system_status result: service_id={response.instance_id} healthy={response.data.healthy}",
        flush=True,
    )

async def setup(parameters, node_runner) -> list[asyncio.Task]:
    return [asyncio.create_task(poll_service(node_runner))]

def main():
    NodeBuilder().run(setup)

if __name__ == "__main__":
    main()
"#;
    let exposer_main = r#"
import asyncio
from peppygen import NodeBuilder
from peppygen.exposed_services import get_system_status

async def serve_requests(node_runner):
    def handler(request):
        print(
            f"received get_system_status request from {request.instance_id}",
            flush=True,
        )
        return get_system_status.Response(healthy=True)
    await get_system_status.handle_requests(node_runner, handler)

async def setup(parameters, node_runner) -> list[asyncio.Task]:
    return [asyncio.create_task(serve_requests(node_runner))]

def main():
    NodeBuilder().run(setup)

if __name__ == "__main__":
    main()
"#;
    let expected_consumer_log =
        format!("get_system_status result: service_id={SOLE_EXPOSER_INSTANCE_ID} healthy=True");
    let ConsumerExposerOutput {
        consumer_stdout,
        consumer_stderr,
        exposer_stdout,
        exposer_stderr,
    } = run_single_exposer_service_flow(
        topology,
        service,
        consumer_main,
        exposer_main,
        &expected_consumer_log,
    )
    .await;

    // `wait_for_stdout_contains` in the flow already proved the line was
    // printed, but we re-assert here so the failure points at the right
    // location if the captured-output flow ever regresses.
    assert!(
        consumer_stdout.contains(&expected_consumer_log),
        "consumer did not receive expected service response (expected log: {expected_consumer_log}).\nstdout:\n{consumer_stdout}\nstderr:\n{consumer_stderr}"
    );

    let expected_request_log =
        format!("received get_system_status request from {SOLE_CONSUMER_INSTANCE_ID}");
    assert!(
        exposer_stdout.contains(&expected_request_log),
        "exposer did not process the get_system_status request.\nstdout:\n{exposer_stdout}\nstderr:\n{exposer_stderr}"
    );
}

/// Two instances expose the same service; the consumer's slot binding routes
/// the request to the bound instance, and the other instance never runs its
/// handler.
#[rstest::rstest]
#[case::peer(crate::helpers::LocalNodesTopology::Peer)]
#[case::router(crate::helpers::LocalNodesTopology::Router)]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn services_communication_multiple_exposed_instances_bound_slot_routes_to_bound_one(
    #[case] topology: crate::helpers::LocalNodesTopology,
) {
    let instance =
        pmi::HonezAdapter::start_router_ephemeral("127.0.0.1", None, pmi::DropWait::Deployed)
            .await
            .expect("failed to start honez router for test");
    let (router_host, router_port) = (instance.host.clone(), instance.port);
    let service = ServicePair::enable_camera();

    // --- Consumer (client) project
    let consumer_instance_id = CONSUMER_INSTANCE_ID;
    let temp_dir_consumer = TempDir::new_in(config_test_support::test_tmp_root()).unwrap();
    let user_node_consumer = generate_node_project::<generator::PythonGenerator>(
        &temp_dir_consumer,
        &python_consumer_stub_node_config("uvc_camera", "v1", "uvc_camera"),
        |generator| {
            generator
                .add_consumed_service(
                    &service.consumed,
                    &service.request_format,
                    &service.response_format,
                    &native_dep("uvc_camera", "v1", "uvc_camera"),
                )
                .unwrap();
        },
    );

    let consumer_runtime_config = test_node_runtime_config(
        &router_host,
        router_port,
        CONSUMER_NODE_NAME,
        consumer_instance_id,
    );
    // Bind the slot to exposer1: only the bound instance may serve the call.
    let consumer_runtime_config = bind_slot(
        consumer_runtime_config,
        "uvc_camera",
        TEST_CORE_NODE,
        "exposer1_instance",
    );
    let consumer_runtime_config = crate::helpers::apply_topology(consumer_runtime_config, topology);
    let consumer_runtime_config_str =
        save_runtime_config(&consumer_runtime_config, temp_dir_consumer.path());

    init_python_user_node(&user_node_consumer);
    let consumer_main = r#"
import asyncio
from peppygen import NodeBuilder
from peppygen.consumed_services.uvc_camera import enable_camera as uvc_camera_enable_camera

async def poll_service(node_runner):
    request = uvc_camera_enable_camera.Request(enable=True)
    camera = uvc_camera_enable_camera.bound_producer(node_runner)
    response = await uvc_camera_enable_camera.poll(node_runner, camera, request, 5.0)
    error_msg = response.data.error_msg if response.data.error_msg is not None else "<none>"
    print(
        f"enable_camera result: enabled={response.data.enabled} error={error_msg}",
        flush=True,
    )

async def setup(parameters, node_runner) -> list[asyncio.Task]:
    return [asyncio.create_task(poll_service(node_runner))]

def main():
    NodeBuilder().run(setup)

if __name__ == "__main__":
    main()
"#;
    let main_file = user_node_consumer.join("main.py");
    fs::write(main_file, consumer_main).expect("failed to write consumer main.py");

    // --- Exposer 1
    let exposer1_instance_id = "exposer1_instance";
    let temp_dir_exposer1 = TempDir::new_in(config_test_support::test_tmp_root()).unwrap();
    let user_node_exposer1 = generate_node_project::<generator::PythonGenerator>(
        &temp_dir_exposer1,
        STUB_PYTHON_NODE_CONFIG,
        |generator| {
            generator
                .add_exposed_service(&service.exposed, None)
                .unwrap();
        },
    );

    let exposer1_runtime_config = test_node_runtime_config(
        &router_host,
        router_port,
        UVC_CAMERA_NODE_NAME,
        exposer1_instance_id,
    );
    let exposer1_runtime_config = crate::helpers::apply_topology(exposer1_runtime_config, topology);
    let exposer1_runtime_config_str =
        save_runtime_config(&exposer1_runtime_config, temp_dir_exposer1.path());

    init_python_user_node(&user_node_exposer1);
    let exposer1_main = r#"
import asyncio
from peppygen import NodeBuilder
from peppygen.exposed_services import enable_camera

async def serve_requests(node_runner):
    def handler(request):
        print(
            f"received enable_camera request for {request.instance_id}: {request.data.enable}",
            flush=True,
        )
        return enable_camera.Response(
            enabled=request.data.enable,
            error_msg="handled",
        )
    await enable_camera.handle_requests(node_runner, handler)

async def setup(parameters, node_runner) -> list[asyncio.Task]:
    return [asyncio.create_task(serve_requests(node_runner))]

def main():
    NodeBuilder().run(setup)

if __name__ == "__main__":
    main()
"#;
    let main_file = user_node_exposer1.join("main.py");
    fs::write(main_file, exposer1_main).expect("failed to write exposer main 1");

    // --- Exposer 2
    let exposer2_instance_id = "exposer2_instance";
    let temp_dir_exposer2 = TempDir::new_in(config_test_support::test_tmp_root()).unwrap();
    let user_node_exposer2 = generate_node_project::<generator::PythonGenerator>(
        &temp_dir_exposer2,
        STUB_PYTHON_NODE_CONFIG,
        |generator| {
            generator
                .add_exposed_service(&service.exposed, None)
                .unwrap();
        },
    );

    let exposer2_runtime_config = test_node_runtime_config(
        &router_host,
        router_port,
        UVC_CAMERA_NODE_NAME,
        exposer2_instance_id,
    );
    let exposer2_runtime_config = crate::helpers::apply_topology(exposer2_runtime_config, topology);
    let exposer2_runtime_config_str =
        save_runtime_config(&exposer2_runtime_config, temp_dir_exposer2.path());

    init_python_user_node(&user_node_exposer2);
    let exposer2_main = r#"
import asyncio
from peppygen import NodeBuilder
from peppygen.exposed_services import enable_camera

async def serve_requests(node_runner):
    def handler(request):
        print(
            f"received enable_camera request for {request.instance_id}: {request.data.enable}",
            flush=True,
        )
        return enable_camera.Response(
            enabled=request.data.enable,
            error_msg="handled_by_exposer2",
        )
    await enable_camera.handle_requests(node_runner, handler)

async def setup(parameters, node_runner) -> list[asyncio.Task]:
    return [asyncio.create_task(serve_requests(node_runner))]

def main():
    NodeBuilder().run(setup)

if __name__ == "__main__":
    main()
"#;
    let main_file = user_node_exposer2.join("main.py");
    fs::write(main_file, exposer2_main).expect("failed to write exposer main 2");

    // Install dependencies for all projects
    init_python_project_venv(&user_node_consumer);
    init_python_project_venv(&user_node_exposer1);
    init_python_project_venv(&user_node_exposer2);

    let messenger = peppylib::MessengerHandle::connect(&router_host, router_port)
        .await
        .expect("failed to create messenger for test control");
    let ctx = test_wait_context(&messenger);

    // Spawn both exposers first so they're ready to handle requests
    let mut exposer1_child = spawn_python_run(
        &user_node_exposer1,
        &[(RUNTIME_CONFIG_VAR_NAME, &exposer1_runtime_config_str)],
    );
    let mut exposer2_child = spawn_python_run(
        &user_node_exposer2,
        &[(RUNTIME_CONFIG_VAR_NAME, &exposer2_runtime_config_str)],
    );

    wait_for_service_reachable_or_exit(
        &ctx,
        UVC_CAMERA_NODE_NAME,
        "enable_camera",
        Some(exposer1_instance_id),
        &mut exposer1_child,
        &user_node_exposer1,
        DEFAULT_WAIT_TIMEOUT,
    )
    .await;
    wait_for_service_reachable_or_exit(
        &ctx,
        UVC_CAMERA_NODE_NAME,
        "enable_camera",
        Some(exposer2_instance_id),
        &mut exposer2_child,
        &user_node_exposer2,
        DEFAULT_WAIT_TIMEOUT,
    )
    .await;

    let mut consumer = CapturedChild::new(spawn_python_run(
        &user_node_consumer,
        &[(RUNTIME_CONFIG_VAR_NAME, &consumer_runtime_config_str)],
    ));

    wait_for_health_service_reachable_or_exit(
        &ctx,
        CONSUMER_NODE_NAME,
        consumer_instance_id,
        &mut consumer.child,
        &user_node_consumer,
        DEFAULT_WAIT_TIMEOUT,
    )
    .await;
    // The `wait_for_stdout_contains` below guarantees the bound exposer
    // already produced the response that the consumer's poll observed.

    // Consumer's poll runs as a background task created in `setup`. Wait
    // for the result line to appear in its stdout before sending shutdown,
    // otherwise the event loop can stop mid-poll and the print is lost.
    let response_prefix = "enable_camera result: enabled=True error=handled";
    consumer.wait_for_stdout_contains(
        response_prefix,
        Duration::from_secs(10),
        &user_node_consumer,
    );

    shut_down_test_node(&messenger, CONSUMER_NODE_NAME, consumer_instance_id).await;
    shut_down_test_node(&messenger, UVC_CAMERA_NODE_NAME, exposer1_instance_id).await;
    shut_down_test_node(&messenger, UVC_CAMERA_NODE_NAME, exposer2_instance_id).await;

    let consumer_output = consumer.wait(Some(Duration::from_secs(10)), &user_node_consumer);
    let exposer_output1 = wait_for_child(
        &mut exposer1_child,
        Some(Duration::from_secs(10)),
        &user_node_exposer1,
    );
    let exposer_output2 = wait_for_child(
        &mut exposer2_child,
        Some(Duration::from_secs(10)),
        &user_node_exposer2,
    );

    let (consumer_stdout, consumer_stderr) =
        assert_exited_successfully("consumer process", &consumer_output);

    let exposer1_stdout = String::from_utf8_lossy_owned(exposer_output1.stdout);
    let exposer1_stderr = String::from_utf8_lossy_owned(exposer_output1.stderr);
    let exposer2_stdout = String::from_utf8_lossy_owned(exposer_output2.stdout);
    let exposer2_stderr = String::from_utf8_lossy_owned(exposer_output2.stderr);

    // The consumer's slot is bound to exposer1, so exposer1 must serve
    // the request and exposer2 must NEVER run its handler; that's the
    // load-bearing safety guarantee of explicit bindings (no discovery
    // race, no wildcard fallback). Identify the responder by the response
    // marker the consumer printed (exposer1 emits `error=handled`,
    // exposer2 emits `error=handled_by_exposer2`).
    let expected_request_log =
        format!("received enable_camera request for {consumer_instance_id}: True");
    let consumer_saw_exposer2 = consumer_stdout.contains("error=handled_by_exposer2");
    let consumer_saw_exposer1 = consumer_stdout
        .lines()
        .any(|line| line.trim_end() == "enable_camera result: enabled=True error=handled");
    assert!(
        consumer_saw_exposer1 && !consumer_saw_exposer2,
        "consumer must have received its response from the bound exposer1 only.\nstdout:\n{consumer_stdout}\nstderr:\n{consumer_stderr}"
    );

    assert!(
        exposer1_stdout.contains(&expected_request_log),
        "exposer1 is the bound producer but did not process the enable_camera request.\nstdout:\n{exposer1_stdout}\nstderr:\n{exposer1_stderr}"
    );
    assert!(
        !exposer2_stdout.contains(&expected_request_log),
        "exposer2 must NOT process the enable_camera request: the slot is bound to exposer1 and there is no wildcard fallback.\nstdout:\n{exposer2_stdout}\nstderr:\n{exposer2_stderr}"
    );
}
