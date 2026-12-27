//! End-to-end proof of the generated write access (Rust): one generated node
//! takes commands, sends them under a grant and under a link, and reads what
//! another device is commanded. Its tests drive each role through the
//! generated harness and mocks, over a real router.

use crate::command_fixtures::{command_node_config, register_command_node};
use crate::helpers::{
    RUST_STUB_EXECUTION, generate_node_project, peppygen_dependency_line,
    peppygen_dev_dependency_line, run_cargo_test, test_wrapper_crate_name,
};
use daemon_config::consts::PEPPYLIB_OUTPUT_PATH;
use std::fs;

const NODE_LIB: &str = r#"
use peppygen::emitted_topics::status;
use peppygen::exposed_services::drive_base;
use peppygen::{Error, NodeRunner, ProducerRef, consumed_topics, emitted_topics, write_access};
use std::sync::Arc;

/// Takes the commands of every driver but the one named `intruder`.
pub async fn setup_device(
    _parameters: peppygen::Parameters,
    node_runner: Arc<NodeRunner>,
) -> peppygen::Result<()> {
    write_access::drive::admit_writers(&node_runner, |writer, _access| {
        if writer.instance.instance_id == "intruder" {
            return Err("only drivers of the lab".to_owned());
        }
        Ok(())
    })?;
    let reports = status::declare_publisher(&node_runner).await?;
    let mut setpoints = consumed_topics::drive::drive_setpoints::subscribe(&node_runner).await?;
    tokio::spawn(async move {
        while let Some((turn, setpoint)) = setpoints.next().await? {
            let Some(permit) = turn.try_apply() else {
                continue;
            };
            let driver = &turn.writer().instance.instance_id;
            let line = format!("{driver} drives at {}", setpoint.linear);
            drop(permit);
            reports.publish(status::build_message(line)?).await?;
        }
        peppygen::Result::Ok(())
    });
    Ok(())
}

/// Drives a base of the slot `bases` each time that the service is called, and
/// reports how that went.
pub async fn setup_on_demand(
    _parameters: peppygen::Parameters,
    node_runner: Arc<NodeRunner>,
) -> peppygen::Result<()> {
    let reports = status::declare_publisher(&node_runner).await?;
    let setpoints = emitted_topics::bases::drive_setpoints::declare_publisher(&node_runner).await?;
    let (ask, mut asked) = tokio::sync::mpsc::unbounded_channel();
    let service_runner = Arc::clone(&node_runner);
    tokio::spawn(async move {
        drive_base::handle_requests(&service_runner, |request| {
            ask.send(request.data).expect("the node drives");
            Ok(())
        })
        .await
    });
    tokio::spawn(async move {
        while let Some(request) = asked.recv().await {
            let line = drive_once(&node_runner, &setpoints, &request).await?;
            reports.publish(status::build_message(line)?).await?;
        }
        peppygen::Result::Ok(())
    });
    Ok(())
}

async fn drive_once(
    node_runner: &NodeRunner,
    setpoints: &peppygen::GrantedPublisher,
    request: &drive_base::RequestData,
) -> peppygen::Result<String> {
    let bases = write_access::bases::bound_producers(node_runner);
    let base: ProducerRef = bases
        .iter()
        .find(|base| base.instance_id == request.base)
        .cloned()
        .expect("the test names a bound base");
    let grant = match write_access::bases::acquire(node_runner, &base).await {
        Ok(grant) => grant,
        Err(Error::WriteAccessHeld { holder, .. }) => {
            return Ok(format!("held by {}", holder.instance.instance_id));
        }
        Err(error) => return Err(error),
    };
    let message = emitted_topics::bases::drive_setpoints::build_message(request.linear)?;
    setpoints.publish(&grant, message).await?;
    grant.release().await;
    Ok("driven".to_owned())
}

/// Drives the base of the slot `base` as soon as it is linked.
pub async fn setup_while_linked(
    _parameters: peppygen::Parameters,
    node_runner: Arc<NodeRunner>,
) -> peppygen::Result<()> {
    let base = write_access::base::bound_producer(&node_runner).clone();
    let setpoints = emitted_topics::base::drive_setpoints::declare_publisher(&node_runner).await?;
    let reports = status::declare_publisher(&node_runner).await?;
    tokio::spawn(async move {
        if !write_access::base::wait_linked(&node_runner, &base).await? {
            return Ok(());
        }
        let message = emitted_topics::base::drive_setpoints::build_message(0.5)?;
        setpoints.publish(&base, message).await?;
        if !write_access::base::wait_unlinked(&node_runner, &base).await? {
            return Ok(());
        }
        reports.publish(status::build_message("lost the base".to_owned())?).await
    });
    Ok(())
}

/// Reports what the base of the slot `watched` is commanded, and by whom.
pub async fn setup_reader(
    _parameters: peppygen::Parameters,
    node_runner: Arc<NodeRunner>,
) -> peppygen::Result<()> {
    let base = write_access::watched::bound_producer(&node_runner).clone();
    let reports = status::declare_publisher(&node_runner).await?;
    let mut setpoints = consumed_topics::watched::drive_setpoints::subscribe(&node_runner).await?;
    let mut writers = write_access::watched::watch_writer(&node_runner, &base).await?;
    let writer_reports = reports.clone();
    tokio::spawn(async move {
        while let Some((device, setpoint)) = setpoints.next().await? {
            let line = format!("{} is driven at {}", device.instance_id, setpoint.linear);
            reports.publish(status::build_message(line)?).await?;
        }
        peppygen::Result::Ok(())
    });
    tokio::spawn(async move {
        loop {
            let line = match writers.changed().await {
                Some(writer) => format!("writer {}", writer.instance.instance_id),
                None => "no writer".to_owned(),
            };
            writer_reports.publish(status::build_message(line)?).await?;
        }
        #[allow(unreachable_code)]
        peppygen::Result::Ok(())
    });
    Ok(())
}
"#;

const NODE_TESTS: &str = r#"
use peppygen::fixtures::consumed_topics::drive::drive_setpoints as commands;
use peppygen::fixtures::exposed_services::drive_base;
use peppygen::fixtures::harness::{Config, Harness};
use peppygen::mock::deps::watched::drive_setpoints as watched_commands;
use peppygen::{Error, WriteAccess};
use std::time::Duration;

const PATIENCE: Duration = Duration::from_secs(10);

async fn next_line(harness: &mut Harness) -> String {
    tokio::time::timeout(PATIENCE, harness.emitted.status.next())
        .await
        .expect("the node should report")
        .expect("the report should decode")
        .expect("the subscription should be open")
        .line
}

async fn drive(harness: &mut Harness, base: &str, linear: f64) -> String {
    let request = drive_base::RequestData {
        base: base.to_owned(),
        linear,
    };
    drive_base::poll(harness, &request, PATIENCE)
        .await
        .expect("the node should answer");
    next_line(harness).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_node_takes_the_commands_of_one_writer_at_a_time() {
    let (mut harness, _mocks) = Harness::start(NODE::setup_device).await.unwrap();
    let base = harness.devices.drive.clone();

    let refused = base.writer_as("intruder", WriteAccess::OnDemand).await;
    assert!(
        matches!(&refused, Err(Error::WriteAccessRefused { reason, .. }) if reason == "only drivers of the lab"),
        "{refused:?}"
    );

    let first = base.writer_as("first", WriteAccess::OnDemand).await.unwrap();
    let second = base.writer_as("second", WriteAccess::OnDemand).await.unwrap();
    let first_commands = commands::Publisher::declare(&first).await.unwrap();
    let second_commands = commands::Publisher::declare(&second).await.unwrap();

    let grant = first.acquire().await.unwrap();
    let turn = grant.turn();
    first_commands
        .publish_in_turn(turn, &commands::Message { linear: 1.0 })
        .await
        .unwrap();
    assert_eq!(next_line(&mut harness).await, "first drives at 1");
    let held = second.acquire().await;
    assert!(
        matches!(&held, Err(Error::WriteAccessHeld { holder, .. }) if holder.instance.instance_id == "first"),
        "{held:?}"
    );

    grant.release().await;
    let grant = second.acquire().await.unwrap();
    first_commands
        .publish_in_turn(turn, &commands::Message { linear: 2.0 })
        .await
        .unwrap();
    second_commands
        .publish_in_turn(grant.turn(), &commands::Message { linear: 3.0 })
        .await
        .unwrap();
    assert_eq!(next_line(&mut harness).await, "second drives at 3");

    harness.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_node_drives_a_base_under_a_grant() {
    let config = Config {
        bases_instance_ids: vec!["left".to_owned(), "right".to_owned()],
        ..Config::default()
    };
    let (mut harness, mut mocks) = Harness::start_with(config, NODE::setup_on_demand)
        .await
        .unwrap();
    let driver = mocks.deps.bases[1]
        .device
        .writer_as("other", WriteAccess::OnDemand)
        .await
        .unwrap();
    let grant = driver.acquire().await.unwrap();
    assert_eq!(drive(&mut harness, "right", 1.0).await, "held by other");

    let mut turns = Vec::new();
    for linear in [2.0, 3.0] {
        assert_eq!(drive(&mut harness, "left", linear).await, "driven");
        let left = &mut mocks.deps.bases[0];
        let (turn, command) = tokio::time::timeout(PATIENCE, left.drive_setpoints.next())
            .await
            .expect("the command should arrive")
            .unwrap()
            .unwrap();
        assert_eq!(command.linear, linear);
        assert_eq!(left.device.writer(), None, "the node released its grant");
        turns.push(turn);
    }
    assert!(turns[0] < turns[1], "each grant is a turn of its own: {turns:?}");

    grant.release().await;
    assert_eq!(drive(&mut harness, "right", 4.0).await, "driven");
    harness.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_linked_node_drives_its_base_without_asking() {
    let (mut harness, mut mocks) = Harness::start(NODE::setup_while_linked).await.unwrap();
    let base = &mut mocks.deps.base;
    let (turn, command) = tokio::time::timeout(PATIENCE, base.drive_setpoints.next())
        .await
        .expect("the command should arrive")
        .unwrap()
        .unwrap();
    assert_eq!(command.linear, 0.5);
    assert_eq!(base.device.turn(), Some(turn));
    let refused = base.device.writer_as("other", WriteAccess::OnDemand).await;
    let refused = refused.expect_err("a linked writer excludes every other one");
    assert!(
        refused.to_string().contains(harness.node_producer_ref().instance_id.as_str()),
        "{refused}"
    );

    base.device.free().await;
    assert_eq!(next_line(&mut harness).await, "lost the base");
    harness.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_node_reads_what_another_writer_commands() {
    let (mut harness, mocks) = Harness::start(NODE::setup_reader).await.unwrap();
    let base = &mocks.deps.watched.device;
    let driver = base.writer_as("driver", WriteAccess::OnDemand).await.unwrap();
    let driver_commands = watched_commands::Publisher::declare(&driver).await.unwrap();

    let grant = driver.acquire().await.unwrap();
    assert_eq!(next_line(&mut harness).await, "writer driver");
    let turn = grant.turn();
    driver_commands
        .publish_in_turn(turn, &watched_commands::Message { linear: 1.5 })
        .await
        .unwrap();
    assert_eq!(next_line(&mut harness).await, "mock-watched is driven at 1.5");

    grant.release().await;
    assert_eq!(next_line(&mut harness).await, "no writer");
    driver_commands
        .publish_in_turn(turn, &watched_commands::Message { linear: 9.0 })
        .await
        .unwrap();
    let grant = driver.acquire().await.unwrap();
    assert_eq!(next_line(&mut harness).await, "writer driver");
    driver_commands
        .publish_in_turn(grant.turn(), &watched_commands::Message { linear: 2.5 })
        .await
        .unwrap();
    assert_eq!(next_line(&mut harness).await, "mock-watched is driven at 2.5");
    harness.shutdown().await.unwrap();
}
"#;

#[test]
fn a_generated_node_takes_sends_and_reads_commands() {
    let temp_dir = tempfile::TempDir::new_in(config_test_support::test_tmp_root()).unwrap();
    let user_node = generate_node_project::<generator::RustGenerator>(
        &temp_dir,
        &command_node_config(RUST_STUB_EXECUTION),
        |generator| {
            generator.set_node_identity("generated_node", "v1");
            register_command_node(generator);
        },
    );

    let crate_name = test_wrapper_crate_name(&user_node);
    let manifest = format!(
        r#"[package]
name = "{crate_name}"
version = "0.1.0"
edition = "2024"

[lib]
name = "{crate_name}"
path = "src/lib.rs"

[dependencies]
tokio = {{ version = "1", features = ["macros", "rt-multi-thread", "time"] }}
peppylib = {{ path = "{PEPPYLIB_OUTPUT_PATH}" }}
{main_dep}
{dev_dep}
"#,
        main_dep = peppygen_dependency_line(&user_node),
        dev_dep = peppygen_dev_dependency_line(&user_node),
    );
    fs::write(user_node.join("Cargo.toml"), manifest).unwrap();
    fs::create_dir_all(user_node.join("src")).unwrap();
    fs::write(user_node.join("src/lib.rs"), NODE_LIB).unwrap();
    fs::create_dir_all(user_node.join("tests")).unwrap();
    fs::write(
        user_node.join("tests/write_access.rs"),
        NODE_TESTS.replace("NODE::", &format!("{crate_name}::")),
    )
    .unwrap();

    run_cargo_test(&user_node);
}
