//! End-to-end proof of the generated code of named endpoints (Rust): one
//! generated node offers the cameras and the base of two robots, and reads a
//! set of cameras of one instance. Its tests drive each role through the
//! generated harness and mocks, over a real router.

use crate::endpoint_fixtures::{endpoint_node_config, register_endpoint_node};
use crate::helpers::{RUST_STUB_EXECUTION, generate_node_project, run_harness_tests};

const NODE_LIB: &str = r#"
use peppygen::consumed_actions::feeds::pan as feed_pan;
use peppygen::consumed_services::feeds::set_exposure as feed_exposure;
use peppygen::emitted_topics::{self, status};
use peppygen::exposed_actions::cameras::pan;
use peppygen::exposed_services::cameras::set_exposure;
use peppygen::exposed_services::toggle_robot;
use peppygen::{
    DEFAULT_FEEDBACK_BOUND, DeviceEndpoint, EndpointGroup, NodeRunner, ProducerRef, Result,
    consumed_topics,
};
use peppylib::{Payload, TopicPublisher};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

const CALL_BOUND: Duration = Duration::from_secs(10);

/// What each robot has: its named endpoints at each slot.
fn parts() -> BTreeMap<String, Vec<String>> {
    BTreeMap::from([
        ("cameras".to_owned(), vec!["left".to_owned(), "right".to_owned()]),
        ("wide_cameras".to_owned(), vec!["left".to_owned()]),
        ("bases".to_owned(), vec!["wheels".to_owned()]),
    ])
}

/// Simulates the robots `alpha` and `beta`, and detaches or attaches one when
/// the service is called.
pub async fn setup_simulator(
    _parameters: peppygen::Parameters,
    node_runner: Arc<NodeRunner>,
) -> Result<()> {
    let reports = status::declare_publisher(&node_runner).await?;
    let mut lives = BTreeMap::from([("alpha".to_owned(), 1), ("beta".to_owned(), 1)]);
    let mut robots = BTreeMap::new();
    for (robot, life) in &lives {
        let group = attach(&node_runner, robot, *life, &reports).await?;
        robots.insert(robot.clone(), group);
    }

    let (ask, mut asked) = tokio::sync::mpsc::unbounded_channel();
    let service_runner = Arc::clone(&node_runner);
    tokio::spawn(async move {
        toggle_robot::handle_requests(&service_runner, |request| {
            ask.send(request.data.robot).expect("the node simulates");
            Ok(())
        })
        .await
    });
    tokio::spawn(async move {
        while let Some(robot) = asked.recv().await {
            let state = match robots.remove(&robot) {
                Some(group) => {
                    group.withdraw().await;
                    "detached"
                }
                None => {
                    let life = lives.get_mut(&robot).expect("a known robot");
                    *life += 1;
                    let group = attach(&node_runner, &robot, *life, &reports).await?;
                    robots.insert(robot.clone(), group);
                    "attached"
                }
            };
            report(&reports, format!("{robot} is {state}")).await?;
        }
        Result::Ok(())
    });
    Ok(())
}

async fn attach(
    node_runner: &Arc<NodeRunner>,
    robot: &str,
    life: u32,
    reports: &TopicPublisher,
) -> Result<EndpointGroup> {
    let group = node_runner.open_endpoints(Some(robot), &parts())?;
    for endpoint in group.endpoints().cloned() {
        match endpoint.name().slot().as_str() {
            "cameras" => {
                let frames =
                    emitted_topics::cameras::frames::declare_publisher(node_runner, &endpoint)
                        .await?;
                tokio::spawn(render(endpoint.clone(), frames, reports.clone(), move |name| {
                    emitted_topics::cameras::frames::build_message(name, life, [0; 3])
                }));
                serve_camera(node_runner, endpoint).await?;
            }
            "wide_cameras" => {
                let frames =
                    emitted_topics::wide_cameras::frames::declare_publisher(node_runner, &endpoint)
                        .await?;
                tokio::spawn(render(endpoint, frames, reports.clone(), move |name| {
                    emitted_topics::wide_cameras::frames::build_message(name, life, [0; 5])
                }));
            }
            _ => drive(node_runner, endpoint, reports.clone()).await?,
        }
    }
    group.offer().await?;
    Ok(group)
}

async fn report(reports: &TopicPublisher, line: String) -> Result<()> {
    reports.publish(status::build_message(line)?).await
}

/// Renders a camera while it has a reader, and does nothing while it has none.
async fn render(
    endpoint: DeviceEndpoint,
    frames: TopicPublisher,
    reports: TopicPublisher,
    frame: impl Fn(String) -> Result<Payload>,
) -> Result<()> {
    let name = endpoint.name().to_string();
    let mut links = endpoint.watch_links();
    let mut linked = links.is_linked();
    loop {
        if !linked {
            linked = links.changed().await;
            continue;
        }
        report(&reports, format!("{name} renders")).await?;
        while linked {
            if frames.publish(frame(name.clone())?).await.is_err() {
                return Ok(());
            }
            tokio::select! {
                now = links.changed() => linked = now,
                () = tokio::time::sleep(Duration::from_millis(5)) => {}
            }
        }
        report(&reports, format!("{name} rests")).await?;
    }
}

async fn serve_camera(node_runner: &Arc<NodeRunner>, endpoint: DeviceEndpoint) -> Result<()> {
    let mut action = pan::ActionHandle::expose(node_runner, &endpoint).await?;
    let camera = endpoint.name().to_string();
    let answered = camera.clone();
    let service_runner = Arc::clone(node_runner);
    tokio::spawn(async move {
        set_exposure::handle_requests(&service_runner, &endpoint, |_request| {
            Ok(set_exposure::Response::new(answered.clone()))
        })
        .await
    });
    tokio::spawn(async move {
        while let Some(goal) = action
            .handle_goal_next_request(|_request| Ok(pan::GoalDecision::accept()))
            .await?
        {
            let angle = goal.request().data.angle;
            goal.publish_feedback(angle).await?;
            if angle >= 0.0 {
                goal.complete(camera.clone()).await?;
                continue;
            }
            goal.cancel_signal().await;
            let reason = goal.cancel_cause().expect("the goal is cancelled").reason();
            goal.complete_cancelled(reason, camera.clone()).await?;
        }
        Result::Ok(())
    });
    Ok(())
}

async fn drive(
    node_runner: &Arc<NodeRunner>,
    endpoint: DeviceEndpoint,
    reports: TopicPublisher,
) -> Result<()> {
    let mut setpoints =
        consumed_topics::bases::drive_setpoints::subscribe(node_runner, &endpoint).await?;
    tokio::spawn(async move {
        while let Some((_turn, setpoint)) = setpoints.next().await? {
            report(&reports, format!("{} drives at {}", endpoint.name(), setpoint.linear)).await?;
        }
        Result::Ok(())
    });
    Ok(())
}

/// Serves the camera of one slot at an endpoint of another.
pub async fn setup_mixed_up(
    _parameters: peppygen::Parameters,
    node_runner: Arc<NodeRunner>,
) -> Result<()> {
    let group = node_runner.open_endpoints(Some("alpha"), &parts())?;
    let wide = group.endpoint("wide_cameras", "left")?;
    emitted_topics::cameras::frames::declare_publisher(&node_runner, &wide).await?;
    Ok(())
}

/// Reads the frames of every camera of the slot `feeds`, and calls each camera
/// once with its place in the slot.
pub async fn setup_reader(
    _parameters: peppygen::Parameters,
    node_runner: Arc<NodeRunner>,
) -> Result<()> {
    let reports = status::declare_publisher(&node_runner).await?;
    let mut frames = consumed_topics::feeds::frames::subscribe(&node_runner).await?;
    let sightings = reports.clone();
    tokio::spawn(async move {
        while let Some((camera, frame)) = frames.next().await? {
            report(&sightings, format!("{} shows {}", camera.link_target(), frame.camera)).await?;
        }
        Result::Ok(())
    });
    let cameras = consumed_topics::feeds::frames::bound_producers(&node_runner);
    for (place, camera) in cameras.iter().cloned().enumerate() {
        let (node_runner, reports) = (Arc::clone(&node_runner), reports.clone());
        tokio::spawn(async move { call(&node_runner, &camera, place as f64, &reports).await });
    }
    Ok(())
}

async fn call(
    node_runner: &NodeRunner,
    camera: &ProducerRef,
    place: f64,
    reports: &TopicPublisher,
) -> Result<()> {
    let request = feed_exposure::Request::new(place);
    let answer = feed_exposure::poll(node_runner, camera, CALL_BOUND, request).await?;
    let goal = feed_pan::GoalRequest { angle: place };
    let mut goal =
        feed_pan::ActionHandle::fire_goal(node_runner, camera, CALL_BOUND, goal, DEFAULT_FEEDBACK_BOUND)
            .await?;
    let feedback = goal.on_next_feedback_message().await?;
    let feed_pan::ResultOutcome::Completed(result) = goal.get_result(CALL_BOUND).await?.outcome
    else {
        panic!("the camera completes the goal");
    };
    let line = format!(
        "{} exposed {}, panned {} to {}",
        camera.link_target(),
        answer.data.camera,
        result.camera,
        feedback.angle
    );
    report(reports, line).await
}
"#;

const NODE_TESTS: &str = r#"
use peppygen::fixtures::consumed_topics::bases::drive_setpoints as commands;
use peppygen::fixtures::emitted_topics::{cameras, wide_cameras};
use peppygen::fixtures::exposed_actions::cameras::pan;
use peppygen::fixtures::exposed_services::cameras::set_exposure;
use peppygen::fixtures::exposed_services::toggle_robot;
use peppygen::fixtures::harness::{Config, Harness};
use peppygen::mock::deps::feeds;
use peppygen::{DEFAULT_FEEDBACK_BOUND, Error, WriteAccess};
use std::time::Duration;

const PATIENCE: Duration = Duration::from_secs(10);

/// The lines of the node up to `line`, which is the last of them.
async fn lines_until(harness: &mut Harness, line: &str) -> Vec<String> {
    let mut lines = Vec::new();
    while lines.last().is_none_or(|last| last != line) {
        let next = tokio::time::timeout(PATIENCE, harness.emitted.status.next())
            .await
            .unwrap_or_else(|_| panic!("no line `{line}` in {lines:?}"))
            .expect("the report should decode")
            .expect("the subscription should be open");
        lines.push(next.line);
    }
    lines
}

async fn toggle(harness: &Harness, robot: &str) {
    let request = toggle_robot::RequestData { robot: robot.to_owned() };
    toggle_robot::poll(harness, &request, PATIENCE)
        .await
        .expect("the node should answer");
}

async fn next_frame(frames: &mut cameras::frames::Subscription) -> cameras::frames::Message {
    tokio::time::timeout(PATIENCE, frames.next())
        .await
        .expect("the camera should render")
        .expect("the frame should decode")
        .expect("the subscription should be open")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_camera_renders_for_its_own_readers_only() {
    let (mut harness, _mocks) = Harness::start(NODE::setup_simulator).await.unwrap();
    let mut alpha = cameras::frames::subscribe(&harness, "alpha.left").await.unwrap();
    let mut beta = cameras::frames::subscribe(&harness, "beta.left").await.unwrap();
    for _ in 0..10 {
        assert_eq!(next_frame(&mut alpha).await.camera, "cameras/alpha.left");
        assert_eq!(next_frame(&mut beta).await.camera, "cameras/beta.left");
    }

    drop(alpha);
    let mut lines = lines_until(&mut harness, "cameras/alpha.left rests").await;
    next_frame(&mut beta).await;
    let mut wide = wide_cameras::frames::subscribe(&harness, "alpha.left").await.unwrap();
    let frame = tokio::time::timeout(PATIENCE, wide.next()).await.unwrap().unwrap().unwrap();
    assert_eq!((frame.camera.as_str(), frame.pixels), ("wide_cameras/alpha.left", [0; 5]));
    lines.extend(lines_until(&mut harness, "wide_cameras/alpha.left renders").await);
    lines.sort();
    assert_eq!(
        lines,
        [
            "cameras/alpha.left renders",
            "cameras/alpha.left rests",
            "cameras/beta.left renders",
            "wide_cameras/alpha.left renders",
        ],
        "a camera with no reader rests"
    );
    harness.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_call_and_a_command_reach_the_endpoint_that_they_name() {
    let (mut harness, _mocks) = Harness::start(NODE::setup_simulator).await.unwrap();
    for (place, endpoint) in ["alpha.left", "alpha.right", "beta.left"].into_iter().enumerate() {
        let camera = format!("cameras/{endpoint}");
        let request = set_exposure::RequestData { exposure: 0.5 };
        let answer = set_exposure::poll(&harness, endpoint, &request, PATIENCE).await.unwrap();
        assert_eq!(answer.camera, camera);

        let request = pan::GoalRequestData { angle: place as f64 };
        let mut goal =
            pan::send_goal(&harness, endpoint, &request, DEFAULT_FEEDBACK_BOUND, PATIENCE)
                .await
                .unwrap();
        assert_eq!(goal.on_next_feedback().await.unwrap().angle, place as f64);
        let result = goal.get_result(PATIENCE).await.unwrap().outcome;
        assert!(
            matches!(&result, pan::ResultOutcome::Completed(data) if data.camera == camera),
            "{result:?}"
        );
    }

    for (robot, linear) in [("alpha", 1.0), ("beta", 2.0)] {
        let base = harness.device(&format!("bases/{robot}.wheels")).unwrap();
        let driver = base.writer_as(robot, WriteAccess::OnDemand).await.unwrap();
        let driving = commands::Publisher::declare(&driver).await.unwrap();
        let grant = driver.acquire().await.unwrap();
        let command = commands::Message { linear };
        driving.publish_in_turn(grant.turn(), &command).await.unwrap();
        assert_eq!(
            lines_until(&mut harness, &format!("bases/{robot}.wheels drives at {linear}")).await.len(),
            1,
            "no other base drives"
        );
    }
    harness.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_robot_that_leaves_ends_what_its_endpoints_serve_and_no_other_robot_sees_it() {
    let (mut harness, _mocks) = Harness::start(NODE::setup_simulator).await.unwrap();
    let mut alpha = cameras::frames::subscribe(&harness, "alpha.left").await.unwrap();
    let mut beta = cameras::frames::subscribe(&harness, "beta.left").await.unwrap();
    assert_eq!(next_frame(&mut beta).await.life, 1);
    let request = pan::GoalRequestData { angle: -1.0 };
    let mut goal =
        pan::send_goal(&harness, "beta.left", &request, DEFAULT_FEEDBACK_BOUND, PATIENCE)
            .await
            .unwrap();
    goal.on_next_feedback().await.unwrap();

    toggle(&harness, "beta").await;
    lines_until(&mut harness, "beta is detached").await;
    let request = set_exposure::RequestData { exposure: 0.5 };
    let refused =
        set_exposure::poll(&harness, "beta.left", &request, Duration::from_millis(300)).await;
    assert!(refused.is_err(), "{refused:?}");
    assert!(harness.device("bases/beta.wheels").is_err());
    next_frame(&mut alpha).await;

    toggle(&harness, "beta").await;
    lines_until(&mut harness, "beta is attached").await;
    let mut frame = next_frame(&mut beta).await;
    while frame.life == 1 {
        frame = next_frame(&mut beta).await;
    }
    for _ in 0..5 {
        assert_eq!(frame.life, 2, "no frame of the first life comes after one of the second");
        frame = next_frame(&mut beta).await;
    }
    let answer = set_exposure::poll(&harness, "beta.left", &request, PATIENCE).await.unwrap();
    assert_eq!(answer.camera, "cameras/beta.left");
    assert_eq!(next_frame(&mut alpha).await.life, 1);
    harness.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_module_of_a_slot_refuses_the_endpoint_of_another() {
    let (harness, _mocks) = Harness::start(NODE::setup_mixed_up).await.unwrap();
    let error = harness.shutdown().await.expect_err("the setup should fail");
    assert!(
        matches!(&error, Error::WrongSlot { link_id, .. } if link_id == "cameras"),
        "{error:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reader_tells_the_cameras_of_one_instance_apart() {
    let targets = ["sim/rgb/alpha.left", "sim/rgb/beta.left"];
    let config = Config {
        feeds_targets: targets.map(str::to_owned).to_vec(),
        ..Config::default()
    };
    let (mut harness, mut mocks) = Harness::start_with(config, NODE::setup_reader).await.unwrap();
    for (place, target) in targets.iter().enumerate() {
        let camera = &mut mocks.deps.feeds[place];
        let (request, responder) = camera.set_exposure.next_request(PATIENCE).await.unwrap();
        assert_eq!(request.exposure, place as f64);
        let camera_name = format!("camera {place}");
        responder
            .respond(feeds::set_exposure::ResponseData::new(camera_name.clone()))
            .await
            .unwrap();
        let pending = camera.pan.next_goal(PATIENCE).await.unwrap();
        assert_eq!(pending.request.angle, place as f64);
        let goal = pending.accept().await.unwrap();
        let angle = 10.0 + place as f64;
        goal.publish_feedback(&feeds::pan::FeedbackMessage { angle }).await.unwrap();
        goal.complete(&feeds::pan::ResultResponseData::new(camera_name.clone())).await.unwrap();
        let line = format!("{target} exposed {camera_name}, panned {camera_name} to {angle}");
        assert_eq!(lines_until(&mut harness, &line).await.len(), 1);

        let frame = feeds::frames::Message { camera: camera_name.clone(), life: 1, pixels: [0; 3] };
        camera.frames.publish(&frame).await.unwrap();
        let line = format!("{target} shows {camera_name}");
        assert_eq!(lines_until(&mut harness, &line).await.len(), 1);
    }
    harness.shutdown().await.unwrap();
}
"#;

#[test]
fn a_generated_node_offers_and_reads_named_endpoints() {
    let temp_dir = tempfile::TempDir::new_in(config_test_support::test_tmp_root()).unwrap();
    let user_node = generate_node_project::<generator::RustGenerator>(
        &temp_dir,
        &endpoint_node_config(RUST_STUB_EXECUTION),
        |generator| {
            generator.set_node_identity("generated_node", "v1");
            register_endpoint_node(generator);
        },
    );
    run_harness_tests(&user_node, NODE_LIB, NODE_TESTS);
}
