use super::*;
use common::{new_test_data_dir, start_peer};
use config::node::{QoSProfile, TopicRetention};
use peppy_machine_proof::test_support::TestMachineCa;
use peppylib::messaging::TopicMessenger;
use peppylib::testing::EphemeralRouter;
use pmi::{MessengerBackend, SenderTarget, TopicBuffer, TopicWireReceiver, TopicWireSender};

const ROBOT: &str = "robot";
const PILOT: &str = "pilot";
const COMMAND: &str = "drive_setpoints";

async fn shutdown(mut daemon: StartedCoreNode) {
    daemon.shutdown_token.cancel();
    daemon.task.0.abort();
    match (&mut daemon.task.0).await {
        Ok(result) => result.expect("the daemon stops cleanly"),
        Err(error) => assert!(error.is_cancelled(), "the daemon failed: {error}"),
    }
    daemon
        .shared_messenger
        .lock()
        .await
        .stop_session()
        .await
        .expect("the session closes");
}

async fn acquire(writer: &OnDemand, robot: &StartedCoreNode, attempt: u64) -> TurnId {
    let answer = writer.acquire(robot, attempt).await;
    let WriteAcquireResponse::Granted(grant) = answer else {
        panic!("the remote writer gets a turn: {answer:?}");
    };
    grant.turn_id().expect("a turn")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delayed_command_is_refused_after_the_device_daemon_restarts() {
    let router = EphemeralRouter::start().await.expect("a router");
    let ca = Arc::new(TestMachineCa::root("the federation"));
    let robot_root = new_test_data_dir();
    let cloud_root = new_test_data_dir();
    let cloud = start_peer(&router, CLOUD, &ca, &cloud_root).await;
    let boot_robot = async || {
        let robot = start_peer(&router, ROBOT, &ca, &robot_root).await;
        let files = add_nodes(
            &robot,
            &[TestNode::device(BASE, "drive_link", Cardinality::One)],
        )
        .await;
        let base = Base::start(&robot).await;
        (robot, base, files)
    };
    let (robot, base, _device_files) = boot_robot().await;
    let writer_files = add_nodes(
        &cloud,
        &[TestNode::writer(COMMANDER, WriteAccess::OnDemand)],
    )
    .await;
    let _pilot = Process::of(&cloud, COMMANDER, PILOT).await;
    let endpoint = endpoint(&robot);
    let device = endpoint.device();
    start(&cloud, COMMANDER, PILOT, &[device], common::never()).await;
    let writer = OnDemand::running(&cloud, &writer_files[0], PILOT).await;

    let contract = SenderTarget::contract("drive_link", TEST_NODE_TAG).expect("a contract");
    let sender = TopicWireSender::to_device(CLOUD, PILOT, contract.clone(), COMMAND, device)
        .expect("a command address");
    let publisher = cloud
        .shared_messenger
        .lock()
        .await
        .declare_topic_publisher(
            &sender,
            QoSProfile::SensorData.into(),
            TopicRetention::LiveOnly,
        )
        .expect("a command publisher");
    let delayed = acquire(&writer, &robot, 1).await;
    let waiting = base.gate.take(Some(delayed)).expect("a queued command");
    writer.release(&robot, 1).await;
    let second = acquire(&writer, &robot, 2).await;
    assert!(second > delayed);
    assert!(waiting.try_apply().is_none());
    assert!(base.gate.take(Some(second)).is_some());

    stop(&robot, BASE_ID).await;
    drop(base);
    shutdown(robot).await;
    let (robot, base, _new_files) = boot_robot().await;
    let current = acquire(&writer, &robot, 3).await;
    let observed = ask_as(
        &robot,
        &cloud.caller_handle,
        CLOUD,
        CALLER_INSTANCE_ID,
        &EndpointStateRequest {
            endpoint: endpoint.clone(),
        },
    )
    .await
    .expect("a remote reader learns the active turn");
    assert_eq!(observed.0.turn_id(), Some(current));

    let receiver = TopicWireReceiver::written_to(ROBOT, BASE_ID, contract.clone(), device, COMMAND)
        .expect("the command subscription");
    let mut commands = robot
        .shared_messenger
        .lock()
        .await
        .subscribe_topic(
            &receiver,
            QoSProfile::SensorData.into(),
            TopicRetention::LiveOnly,
            TopicBuffer::KeepLatest,
        )
        .await
        .expect("the base subscribes");
    assert!(
        TopicMessenger::wait_for_device_subscriber(
            &cloud.caller_handle,
            CLOUD,
            PILOT,
            contract,
            COMMAND,
            device,
            WAIT
        )
        .await
        .expect("the publisher sees the base")
    );
    for (id, accepted) in [(delayed, false), (current, true)] {
        publisher
            .publish_in_turn(bytes::Bytes::from_static(b"forward"), Some(id))
            .await
            .expect("the writer sends a command");
        let message = tokio::time::timeout(WAIT, commands.on_next_message())
            .await
            .expect("the command arrives")
            .expect("the base listens");
        assert_eq!(message.turn(), Some(id));
        let turn = base.gate.take(message.turn());
        assert_eq!(turn.is_some(), accepted, "command from turn {id:?}");
        assert_eq!(turn.and_then(|turn| turn.try_apply()).is_some(), accepted);
    }

    assert!(current > second);
    stop(&cloud, PILOT).await;
    stop(&robot, BASE_ID).await;
    shutdown(robot).await;
    shutdown(cloud).await;
}
