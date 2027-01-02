use super::*;
use daemon_config::daemon_interface::robot_leases::FleetRobot;

fn client(instance: &str) -> ClientRef {
    ClientRef::new("cn-one", instance)
}

/// A book in which each of `holders` runs a `lease` goal from process `g1`.
fn book_with(holders: &[&str]) -> (FleetBook, BTreeMap<String, HoldingGoal>) {
    let mut book = FleetBook::default();
    let goals = holders
        .iter()
        .map(|holder| {
            let goal = book
                .begin_holding(&client(holder), "g1")
                .expect("the lease goal starts");
            ((*holder).to_owned(), goal)
        })
        .collect();
    (book, goals)
}

fn kind(refusal: &Refusal) -> RefusalKind {
    refusal.kind
}

fn events(goal: &mut HoldingGoal) -> Vec<(LeaseEventKind, String, String)> {
    let mut read = Vec::new();
    while let Ok(event) = goal.events.try_recv() {
        read.push((event.event, event.robot, event.giver));
    }
    read
}

fn changes(follower: &mut UnboundedReceiver<Change>) -> Vec<(ChangeKind, String)> {
    let mut read = Vec::new();
    while let Ok(change) = follower.try_recv() {
        read.push((change.kind, change.robot));
    }
    read
}

fn holder_of(book: &FleetBook, robot: &str) -> Option<String> {
    book.lease_of(robot)
        .map(|(holder, _)| holder.instance_id.clone())
}

#[test]
fn only_a_client_whose_lease_goal_runs_takes_a_lease() {
    let (mut book, _goals) = book_with(&["run"]);
    let refusal = book
        .take(&client("chat"), "alpha", "tidy")
        .expect_err("no lease goal");
    assert_eq!(kind(&refusal), RefusalKind::PreconditionFailed);
    book.take(&client("run"), "alpha", "tidy")
        .expect("a holder takes a free robot");
    assert_eq!(holder_of(&book, "alpha").as_deref(), Some("run"));
    book.take(&client("run"), "alpha", "tidy")
        .expect("taking a held lease again changes nothing");
}

#[test]
fn a_leased_robot_refuses_another_client_and_names_the_holder() {
    let (mut book, _goals) = book_with(&["run", "headset"]);
    book.take(&client("run"), "alpha", "tidy the table")
        .unwrap();
    let refusal = book
        .take(&client("headset"), "alpha", "teleop")
        .expect_err("leased");
    assert_eq!(
        kind(&refusal),
        RefusalKind::RobotLeases(RobotLeasesFailureKind::Leased)
    );
    assert!(
        refusal.message.contains("`run` on `cn-one`")
            && refusal.message.contains("`tidy the table`"),
        "{}",
        refusal.message
    );
}

#[test]
fn a_transfer_goes_in_two_steps_with_no_gap_and_comes_back_at_the_release() {
    let (mut book, mut goals) = book_with(&["director", "skill", "other"]);
    book.take(&client("director"), "alpha", "run 7").unwrap();
    book.offer(&client("director"), &["alpha".to_owned()], &client("skill"))
        .expect("the holder offers");
    assert_eq!(
        events(goals.get_mut("skill").unwrap()),
        [(
            LeaseEventKind::Offer,
            "alpha".to_owned(),
            "director".to_owned()
        )]
    );
    let view = book.listing();
    assert_eq!(
        view.leases[0].receiver, "skill",
        "the listing gives the receiver"
    );

    // During the offer, no third client takes the robot.
    let refusal = book
        .take(&client("other"), "alpha", "x")
        .expect_err("leased");
    assert_eq!(
        kind(&refusal),
        RefusalKind::RobotLeases(RobotLeasesFailureKind::Leased)
    );

    book.take(&client("skill"), "alpha", "grab")
        .expect("the receiver takes");
    assert_eq!(holder_of(&book, "alpha").as_deref(), Some("skill"));
    let view = book.listing();
    assert_eq!(view.leases[0].giver, "director");
    assert_eq!(view.leases[0].receiver, "");
    assert_eq!(
        events(goals.get_mut("director").unwrap())
            .into_iter()
            .map(|(event, ..)| event)
            .collect::<Vec<_>>(),
        [LeaseEventKind::LeaseEnd]
    );

    let refusal = book
        .offer(&client("skill"), &["alpha".to_owned()], &client("other"))
        .expect_err("a receiver does not offer again");
    assert_eq!(kind(&refusal), RefusalKind::PreconditionFailed);

    book.release(&client("skill"), "alpha")
        .expect("the receiver releases");
    assert_eq!(holder_of(&book, "alpha").as_deref(), Some("director"));
    assert_eq!(
        events(goals.get_mut("director").unwrap()),
        [(
            LeaseEventKind::LeaseBack,
            "alpha".to_owned(),
            "skill".to_owned()
        )]
    );
    assert_eq!(
        book.lease_of("alpha").unwrap().1,
        "run 7",
        "the giver's name returns"
    );
}

#[test]
fn a_lease_goes_back_to_its_giver_when_the_receiver_is_gone_and_ends_when_both_are() {
    let (mut book, _goals) = book_with(&["director", "skill"]);
    book.take(&client("director"), "alpha", "run").unwrap();
    book.offer(&client("director"), &["alpha".to_owned()], &client("skill"))
        .unwrap();
    book.take(&client("skill"), "alpha", "grab").unwrap();
    book.end_holding(&client("skill"), "g1", "its process ended");
    assert_eq!(holder_of(&book, "alpha").as_deref(), Some("director"));

    book.offer(&client("director"), &["alpha".to_owned()], &client("skill"))
        .unwrap();
    let _skill = book.begin_holding(&client("skill"), "g2").unwrap();
    book.take(&client("skill"), "alpha", "grab").unwrap();
    book.end_holding(&client("director"), "g1", "its process ended");
    assert_eq!(
        holder_of(&book, "alpha").as_deref(),
        Some("skill"),
        "the receiver keeps the lease when its giver is gone"
    );
    assert_eq!(book.listing().leases[0].giver, "");
    book.release(&client("skill"), "alpha").unwrap();
    assert_eq!(
        holder_of(&book, "alpha"),
        None,
        "with no giver the lease ends"
    );
}

#[test]
fn an_offer_ends_when_the_receiver_is_gone() {
    let (mut book, _goals) = book_with(&["director", "skill"]);
    book.take(&client("director"), "alpha", "run").unwrap();
    book.offer(&client("director"), &["alpha".to_owned()], &client("skill"))
        .unwrap();
    book.end_holding(&client("skill"), "g1", "gone");
    assert_eq!(book.listing().leases[0].receiver, "");
    assert_eq!(holder_of(&book, "alpha").as_deref(), Some("director"));
}

#[test]
fn an_open_lease_lets_any_client_move_and_a_transfer_closes_it() {
    let (mut book, _goals) = book_with(&["director", "skill"]);
    book.take(&client("director"), "alpha", "run").unwrap();
    let headset = client("headset");
    assert!(book.move_refusal(&headset, Some("alpha")).is_some());
    book.open(&client("director"), "alpha").unwrap();
    assert_eq!(book.move_refusal(&headset, Some("alpha")), None);
    assert_eq!(book.move_refusal(&client("skill"), Some("alpha")), None);
    book.offer(&client("director"), &["alpha".to_owned()], &client("skill"))
        .unwrap();
    book.take(&client("skill"), "alpha", "grab").unwrap();
    assert!(
        !book.listing().leases[0].open,
        "a transfer closes an open lease"
    );
    assert!(book.move_refusal(&headset, Some("alpha")).is_some());
}

/// A book in which `director` holds the lease of `alpha` open, and `hands`
/// and `headset` can take the robot over.
fn book_with_an_open_lease() -> (FleetBook, BTreeMap<String, HoldingGoal>) {
    let (mut book, goals) = book_with(&["director", "hands", "headset"]);
    book.take(&client("director"), "alpha", "run").unwrap();
    book.open(&client("director"), "alpha").unwrap();
    (book, goals)
}

/// `instance` takes `alpha` over, as its take-over `number`.
fn take_over(book: &mut FleetBook, instance: &str, number: u64) -> Result<(), Refusal> {
    book.take_over(
        &client(instance),
        "alpha",
        &format!("driven by {instance}"),
        number,
    )
}

#[test]
fn one_client_at_a_time_takes_a_robot_over_and_the_refusal_names_it() {
    for (first, second) in [("hands", "headset"), ("headset", "hands")] {
        let (mut book, _goals) = book_with_an_open_lease();
        take_over(&mut book, first, 1).expect("the first take-over");
        let refusal = take_over(&mut book, second, 1).expect_err("the robot is taken over");
        assert_eq!(
            kind(&refusal),
            RefusalKind::RobotLeases(RobotLeasesFailureKind::TakenOver)
        );
        assert!(
            refusal.message.contains(&format!("`{first}` on `cn-one`"))
                && refusal.message.contains(&format!("`driven by {first}`")),
            "{}",
            refusal.message
        );
        take_over(&mut book, first, 1).expect("the same take-over again changes nothing");

        book.end_take_over(&client(second), "alpha", 1)
            .expect("the end of a take-over that never started");
        take_over(&mut book, second, 2).expect_err("the end of another client frees nothing");
        book.end_take_over(&client(first), "alpha", 1).unwrap();
        take_over(&mut book, second, 2).expect("the robot is free again");
    }
}

#[test]
fn a_take_over_changes_nothing_for_the_holder_and_for_every_other_client() {
    let (mut book, _goals) = book_with_an_open_lease();
    let mut follower = book.follow(&client("follower"), "1").changes;
    let before = book.listing();
    take_over(&mut book, "headset", 1).unwrap();
    assert_eq!(book.listing(), before);
    assert_eq!(changes(&mut follower), []);
    for mover in ["director", "chat", "hands", "headset"] {
        assert_eq!(
            book.move_refusal(&client(mover), Some("alpha")),
            None,
            "{mover}"
        );
    }
}

#[test]
fn a_take_over_needs_the_open_lease_of_another_client() {
    let (mut book, _goals) = book_with(&["director", "headset"]);
    let without_a_lease = take_over(&mut book, "headset", 1).expect_err("no lease");
    assert_eq!(kind(&without_a_lease), RefusalKind::PreconditionFailed);

    book.take(&client("director"), "alpha", "run").unwrap();
    let closed = take_over(&mut book, "headset", 1).expect_err("the lease is closed");
    assert_eq!(
        kind(&closed),
        RefusalKind::RobotLeases(RobotLeasesFailureKind::Leased)
    );
    assert!(closed.message.contains("`director`"), "{}", closed.message);

    book.open(&client("director"), "alpha").unwrap();
    let of_its_own = take_over(&mut book, "director", 1).expect_err("the holder itself");
    assert_eq!(kind(&of_its_own), RefusalKind::PreconditionFailed);
    let without_a_goal = take_over(&mut book, "chat", 1).expect_err("no lease goal");
    assert_eq!(kind(&without_a_goal), RefusalKind::PreconditionFailed);

    take_over(&mut book, "headset", 1).expect("each refusal left the robot free");
}

/// Each way in which a take-over ends with the open time of its lease.
#[test]
fn a_take_over_ends_when_its_lease_closes_ends_or_changes_holder() {
    type End = fn(&mut FleetBook);
    let ends: [(&str, End); 6] = [
        ("closed", |book| {
            book.close(&client("director"), "alpha").unwrap();
        }),
        ("released", |book| {
            book.release(&client("director"), "alpha").unwrap();
            book.take(&client("director"), "alpha", "run").unwrap();
        }),
        ("the holder is gone", |book| {
            book.end_holding(&client("director"), "g1", "its process ended");
            let _ = book.begin_holding(&client("director"), "g2").unwrap();
            book.take(&client("director"), "alpha", "run").unwrap();
        }),
        ("halted", |book| {
            book.halt("operator");
            book.clear_halt();
            book.take(&client("director"), "alpha", "run").unwrap();
        }),
        ("reset", |book| {
            book.end_every_lease("the stack was reset");
            book.take(&client("director"), "alpha", "run").unwrap();
        }),
        ("given and given back", |book| {
            let _skill = book.begin_holding(&client("skill"), "g1").unwrap();
            book.offer(&client("director"), &["alpha".to_owned()], &client("skill"))
                .unwrap();
            book.take(&client("skill"), "alpha", "grab").unwrap();
            book.release(&client("skill"), "alpha").unwrap();
        }),
    ];
    for (how, end) in ends {
        let (mut book, _goals) = book_with_an_open_lease();
        take_over(&mut book, "headset", 1).unwrap();
        end(&mut book);
        let refusal = take_over(&mut book, "headset", 1).expect_err(how);
        assert_eq!(
            kind(&refusal),
            RefusalKind::RobotLeases(RobotLeasesFailureKind::Leased),
            "{how}: the lease is not open"
        );
        book.open(&client("director"), "alpha").unwrap();
        take_over(&mut book, "hands", 1).unwrap_or_else(|refusal| panic!("{how}: {refusal:?}"));
    }
}

#[test]
fn a_take_over_ends_when_its_client_is_gone() {
    let (mut book, _goals) = book_with_an_open_lease();
    take_over(&mut book, "headset", 7).unwrap();
    book.end_take_over(&client("headset"), "alpha", 7).unwrap();
    take_over(&mut book, "headset", 8).unwrap();
    book.end_holding(&client("headset"), "g1", "its process ended");
    take_over(&mut book, "hands", 1).expect("the robot is free");
    assert_eq!(
        holder_of(&book, "alpha").as_deref(),
        Some("director"),
        "the holder keeps its lease"
    );
    book.end_take_over(&client("headset"), "alpha", 8)
        .expect_err("no lease goal of the client runs");

    book.end_take_over(&client("hands"), "alpha", 1).unwrap();
    let _next = book.begin_holding(&client("headset"), "g2").unwrap();
    take_over(&mut book, "headset", 1).expect("a new process counts from 1");
}

/// The daemon can read the two requests of a client in either order, as each
/// is its own call: an end holds for a start that the daemon reads later.
#[test]
fn a_start_that_the_daemon_reads_after_its_end_takes_nothing_over() {
    let (mut book, _goals) = book_with_an_open_lease();
    book.end_take_over(&client("headset"), "alpha", 1).unwrap();
    let late = take_over(&mut book, "headset", 1).expect_err("ended already");
    assert_eq!(kind(&late), RefusalKind::PreconditionFailed);
    take_over(&mut book, "hands", 1).expect("the robot is free");
    book.end_take_over(&client("hands"), "alpha", 1).unwrap();

    take_over(&mut book, "headset", 3).unwrap();
    take_over(&mut book, "headset", 2).expect("an older start leaves the newer one");
    book.end_take_over(&client("headset"), "alpha", 2).unwrap();
    take_over(&mut book, "hands", 2).expect_err("the end of an older one frees nothing");
    book.end_take_over(&client("headset"), "alpha", 3).unwrap();
    take_over(&mut book, "headset", 2).expect_err("an end holds for each one before it");
    take_over(&mut book, "hands", 2).expect("the robot is free");
}

#[test]
fn a_halt_refuses_a_take_over() {
    let (mut book, _goals) = book_with_an_open_lease();
    book.halt("operator");
    let refusal = take_over(&mut book, "headset", 1).expect_err("halted");
    assert_eq!(
        kind(&refusal),
        RefusalKind::RobotLeases(RobotLeasesFailureKind::Halted)
    );
}

#[test]
fn the_move_check_follows_the_leases_and_the_halt() {
    let (mut book, _goals) = book_with(&["director"]);
    let chat = client("chat");
    let director = client("director");
    assert_eq!(
        book.move_refusal(&chat, Some("alpha")),
        None,
        "no lease, no holder"
    );
    assert_eq!(book.move_refusal(&chat, None), None, "outside any copy");
    let refusal = book
        .move_refusal(&director, Some("alpha"))
        .expect("a holder without the lease is refused");
    assert_eq!(refusal.failure_kind, RobotLeasesFailureKind::NotLeased);
    assert!(
        refusal.message.contains("never held the lease"),
        "{}",
        refusal.message
    );

    book.take(&director, "alpha", "run").unwrap();
    assert_eq!(book.move_refusal(&director, Some("alpha")), None);
    let refusal = book.move_refusal(&chat, Some("alpha")).expect("leased");
    assert_eq!(refusal.failure_kind, RobotLeasesFailureKind::Leased);

    book.release(&director, "alpha").unwrap();
    let refusal = book
        .move_refusal(&director, Some("alpha"))
        .expect("released");
    assert_eq!(refusal.failure_kind, RobotLeasesFailureKind::NotLeased);
    assert!(
        refusal.message.contains("released it"),
        "{}",
        refusal.message
    );

    book.halt("chat");
    for (asker, robot) in [
        (&chat, Some("alpha")),
        (&chat, None),
        (&director, Some("beta")),
    ] {
        let refusal = book.move_refusal(asker, robot).expect("halted");
        assert_eq!(refusal.failure_kind, RobotLeasesFailureKind::Halted);
    }
}

#[test]
fn the_halt_ends_every_lease_with_no_give_back_and_refuses_leases_until_cleared() {
    let (mut book, mut goals) = book_with(&["director", "skill"]);
    let mut follower = book.follow(&client("follower"), "1").changes;
    book.take(&client("director"), "alpha", "run").unwrap();
    book.offer(&client("director"), &["alpha".to_owned()], &client("skill"))
        .unwrap();
    book.take(&client("skill"), "alpha", "grab").unwrap();
    book.take(&client("director"), "beta", "run").unwrap();
    let _ = changes(&mut follower);
    let _ = events(goals.get_mut("director").unwrap());
    let _ = events(goals.get_mut("skill").unwrap());

    assert!(book.halt("operator"));
    assert_eq!(
        book.listing().leases,
        [],
        "every lease ends, transferred ones too"
    );
    assert_eq!(
        changes(&mut follower),
        [
            (ChangeKind::HaltStart, String::new()),
            (ChangeKind::LeaseEnd, "alpha".to_owned()),
            (ChangeKind::LeaseEnd, "beta".to_owned()),
        ]
    );
    assert_eq!(
        events(goals.get_mut("skill").unwrap())
            .into_iter()
            .map(|(event, robot, _)| (event, robot))
            .collect::<Vec<_>>(),
        [(LeaseEventKind::LeaseEnd, "alpha".to_owned())]
    );
    assert!(!book.halt("operator"), "a second halt changes nothing");
    assert_eq!(changes(&mut follower), []);
    for refusal in [
        book.take(&client("director"), "alpha", "run")
            .expect_err("halted"),
        book.check_join(Some(&client("director")), "gamma")
            .expect_err("a lease holder's join is refused during a halt"),
    ] {
        assert_eq!(
            kind(&refusal),
            RefusalKind::RobotLeases(RobotLeasesFailureKind::Halted)
        );
    }
    book.check_join(Some(&client("chat")), "gamma")
        .expect("a client that holds no lease joins during a halt");

    assert!(book.clear_halt());
    assert!(!book.clear_halt(), "a clear without a halt changes nothing");
    assert_eq!(
        changes(&mut follower),
        [(ChangeKind::HaltEnd, String::new())]
    );
    assert_eq!(book.listing().leases, [], "the clear starts nothing again");
    book.take(&client("director"), "alpha", "run")
        .expect("leases again");
}

#[test]
fn a_restarted_holder_keeps_no_lease_and_its_new_goal_ends_the_old_one() {
    let (mut book, goals) = book_with(&["headset"]);
    book.take(&client("headset"), "alpha", "teleop").unwrap();
    let refusal = book
        .begin_holding(&client("headset"), "g1")
        .err()
        .expect("one goal per process");
    assert_eq!(kind(&refusal), RefusalKind::PreconditionFailed);
    let _next = book.begin_holding(&client("headset"), "g2").unwrap();
    assert!(goals["headset"].ended.is_cancelled(), "the old goal ends");
    assert_eq!(
        holder_of(&book, "alpha"),
        None,
        "the restart keeps no lease"
    );
    book.end_holding(&client("headset"), "g1", "late end of the old goal");
    book.take(&client("headset"), "alpha", "teleop")
        .expect("the late end leaves the new goal");
}

#[test]
fn a_join_and_a_removal_follow_the_leases() {
    let (mut book, _goals) = book_with(&["director", "skill"]);
    book.take(&client("director"), "alpha", "run").unwrap();
    let refusal = book
        .check_join(None, "alpha")
        .expect_err("a join under a leased name");
    assert_eq!(
        kind(&refusal),
        RefusalKind::RobotLeases(RobotLeasesFailureKind::Leased)
    );
    book.check_join(Some(&client("director")), "alpha")
        .expect("the holder joins its leased robot again");

    book.check_join(Some(&client("skill")), "beta").unwrap();
    book.lease_joined(Some(&client("skill")), "beta");
    assert_eq!(
        holder_of(&book, "beta").as_deref(),
        Some("skill"),
        "a holder's join leases"
    );
    book.lease_joined(None, "gamma");
    assert_eq!(
        holder_of(&book, "gamma"),
        None,
        "a join by the command line leases nothing"
    );

    let refusal = book
        .check_removal(None, "alpha")
        .expect_err("the command line removes no leased robot");
    assert_eq!(
        kind(&refusal),
        RefusalKind::RobotLeases(RobotLeasesFailureKind::Leased)
    );
    book.check_removal(Some(&client("director")), "alpha")
        .expect("the holder removes its robot");
    book.offer(&client("director"), &["alpha".to_owned()], &client("skill"))
        .unwrap();
    book.take(&client("skill"), "alpha", "grab").unwrap();
    book.check_removal(Some(&client("director")), "alpha")
        .expect("the giver removes the robot that it gave");
    book.check_removal(None, "gamma")
        .expect("a robot with no lease");
}

#[test]
fn a_reset_ends_every_lease_and_offer_and_followers_read_each_change_in_order() {
    let (mut book, _goals) = book_with(&["director", "skill"]);
    let mut follower = book.follow(&client("follower"), "2").changes;
    book.take(&client("director"), "alpha", "run").unwrap();
    book.open(&client("director"), "alpha").unwrap();
    book.close(&client("director"), "alpha").unwrap();
    book.offer(&client("director"), &["alpha".to_owned()], &client("skill"))
        .unwrap();
    book.note(ChangeKind::Join, "beta");
    book.end_every_lease("the stack was reset");
    assert_eq!(
        changes(&mut follower),
        [
            (ChangeKind::LeaseStart, "alpha".to_owned()),
            (ChangeKind::LeaseOpen, "alpha".to_owned()),
            (ChangeKind::LeaseClose, "alpha".to_owned()),
            (ChangeKind::OfferStart, "alpha".to_owned()),
            (ChangeKind::Join, "beta".to_owned()),
            (ChangeKind::OfferEnd, "alpha".to_owned()),
            (ChangeKind::LeaseEnd, "alpha".to_owned()),
        ]
    );
    assert_eq!(book.listing().leases, []);
    drop(follower);
    book.note(ChangeKind::Join, "gamma");
    assert!(
        book.followers.is_empty(),
        "a follower that went away is dropped"
    );
}

#[test]
fn an_open_close_or_release_of_a_lease_that_the_client_does_not_hold_is_refused() {
    let (mut book, _goals) = book_with(&["director", "skill"]);
    book.take(&client("director"), "alpha", "run").unwrap();
    for refusal in [
        book.open(&client("skill"), "alpha").expect_err("open"),
        book.close(&client("skill"), "alpha").expect_err("close"),
        book.release(&client("skill"), "alpha")
            .expect_err("release"),
        book.offer(&client("skill"), &["alpha".to_owned()], &client("director"))
            .expect_err("offer"),
    ] {
        assert_eq!(
            kind(&refusal),
            RefusalKind::RobotLeases(RobotLeasesFailureKind::NotLeased)
        );
    }
}

#[test]
fn the_software_of_a_robot_runs_while_each_of_its_processes_runs_and_each_change_reaches_the_followers()
 {
    let mut book = FleetBook::default();
    let mut follower = book.follow(&client("follower"), "3").changes;
    let arm = Process::new("cn-desk", "alpha_arm");
    let camera = Process::new("cn-arm", "alpha_camera");
    let robots = [robot_processes("alpha", &[&arm, &camera])];

    book.note_process(arm.clone(), true, &[]);
    book.note_process(camera.clone(), true, &[]);
    book.set_launch(launch_of(&["alpha"]), &robots);
    assert_eq!(book.software_of("alpha"), Some(SoftwareState::Running));
    assert!(
        changes(&mut follower).is_empty(),
        "a robot that joined gets its state with no change"
    );

    book.note_process(camera.clone(), false, &robots);
    book.note_process(arm.clone(), false, &robots);
    book.note_process(arm.clone(), true, &robots);
    assert_eq!(
        changes(&mut follower),
        [(ChangeKind::SoftwareStop, "alpha".to_owned())],
        "one stop, and no start while one process of two runs"
    );
    let mut listings = book.follow(&client("follower"), "4").changes;
    book.note_process(arm.clone(), false, &robots);
    book.note_process(arm, true, &robots);
    assert!(
        listings.try_recv().is_err(),
        "the camera still does not run"
    );
    book.note_process(camera.clone(), true, &robots);
    let started = listings.try_recv().expect("the start of alpha");
    assert_eq!(started.kind, ChangeKind::SoftwareStart);
    assert_eq!(
        started.listing.robots[0].software,
        SoftwareState::Running,
        "the listing of the change gives the state after it"
    );
    book.note_process(camera.clone(), false, &robots);
    let _ = changes(&mut follower);
    book.note_process(Process::new("cn-other", "alpha_camera"), true, &robots);
    assert!(
        changes(&mut follower).is_empty(),
        "an instance of the same id on another machine is another process"
    );
    book.note_process(camera, true, &robots);
    assert_eq!(
        changes(&mut follower),
        [(ChangeKind::SoftwareStart, "alpha".to_owned())]
    );
    assert_eq!(book.software_of("alpha"), Some(SoftwareState::Running));

    book.set_launch(FleetListing::default(), &[]);
    assert_eq!(book.software_of("alpha"), None, "the robot left the stack");
    assert!(changes(&mut follower).is_empty());
}

/// Each lease event of a holder, with its cause.
fn events_with_causes(goal: &mut HoldingGoal) -> Vec<(LeaseEventKind, String, String, String)> {
    let mut read = Vec::new();
    while let Ok(event) = goal.events.try_recv() {
        read.push((event.event, event.robot, event.giver, event.cause));
    }
    read
}

#[test]
fn the_receiver_of_an_offer_hears_each_end_of_it() {
    let (mut book, mut goals) = book_with(&["director", "skill"]);
    let alpha = || vec!["alpha".to_owned()];
    let offer_end_of = |goals: &mut BTreeMap<String, HoldingGoal>| {
        events_with_causes(goals.get_mut("skill").unwrap())
            .into_iter()
            .filter(|(event, ..)| *event == LeaseEventKind::OfferEnd)
            .map(|(_, robot, giver, cause)| (robot, giver, cause))
            .collect::<Vec<_>>()
    };

    book.take(&client("director"), "alpha", "run").unwrap();
    book.offer(&client("director"), &alpha(), &client("skill"))
        .unwrap();
    book.release(&client("director"), "alpha").unwrap();
    assert_eq!(
        offer_end_of(&mut goals),
        [(
            "alpha".to_owned(),
            "director".to_owned(),
            "`director` on `cn-one` released it".to_owned()
        )],
        "a release by the giver"
    );

    book.take(&client("director"), "alpha", "run").unwrap();
    book.offer(&client("director"), &alpha(), &client("skill"))
        .unwrap();
    book.halt("operator");
    let ends = offer_end_of(&mut goals);
    assert_eq!(ends.len(), 1, "a halt: {ends:?}");
    assert!(ends[0].2.contains("halted"), "{ends:?}");
    book.clear_halt();

    book.take(&client("director"), "alpha", "run").unwrap();
    book.offer(&client("director"), &alpha(), &client("skill"))
        .unwrap();
    book.end_holding(&client("director"), "g1", "its process ended");
    let ends = offer_end_of(&mut goals);
    assert_eq!(ends.len(), 1, "the giver is gone: {ends:?}");
    assert!(ends[0].2.contains("its process ended"), "{ends:?}");
}

#[test]
fn an_offer_to_another_receiver_ends_the_offer_before_it() {
    let (mut book, mut goals) = book_with(&["director", "first", "second"]);
    let mut follower = book.follow(&client("follower"), "5").changes;
    let alpha = vec!["alpha".to_owned()];
    book.take(&client("director"), "alpha", "run").unwrap();
    book.offer(&client("director"), &alpha, &client("first"))
        .unwrap();
    book.offer(&client("director"), &alpha, &client("first"))
        .expect("an offer to the same receiver again");
    book.offer(&client("director"), &alpha, &client("second"))
        .unwrap();

    assert_eq!(
        events_with_causes(goals.get_mut("first").unwrap()),
        [
            (
                LeaseEventKind::Offer,
                "alpha".to_owned(),
                "director".to_owned(),
                String::new()
            ),
            (
                LeaseEventKind::OfferEnd,
                "alpha".to_owned(),
                "director".to_owned(),
                "`director` on `cn-one` offered the lease to `second` on `cn-one`".to_owned()
            ),
        ],
        "one offer, and its end when the holder offers the lease to another receiver"
    );
    assert_eq!(
        changes(&mut follower),
        [
            (ChangeKind::LeaseStart, "alpha".to_owned()),
            (ChangeKind::OfferStart, "alpha".to_owned()),
            (ChangeKind::OfferEnd, "alpha".to_owned()),
            (ChangeKind::OfferStart, "alpha".to_owned()),
        ],
        "an offer to the same receiver again changes nothing"
    );
    assert_eq!(book.listing().leases[0].receiver, "second");
    let refusal = book
        .take(&client("first"), "alpha", "grab")
        .expect_err("the first receiver no longer has the offer");
    assert_eq!(
        kind(&refusal),
        RefusalKind::RobotLeases(RobotLeasesFailureKind::Leased)
    );
    book.take(&client("second"), "alpha", "grab")
        .expect("the second receiver takes");
}

#[test]
fn no_client_takes_the_lease_of_a_robot_while_a_removal_of_it_runs() {
    let (mut book, _goals) = book_with(&["director", "skill"]);
    book.begin_removal(None, "alpha")
        .expect("a robot with no lease");
    let refusal = book
        .take(&client("skill"), "alpha", "grab")
        .expect_err("the robot leaves the stack");
    assert_eq!(kind(&refusal), RefusalKind::PreconditionFailed);
    assert!(
        refusal.message.contains("a removal of it runs"),
        "{}",
        refusal.message
    );
    book.take(&client("skill"), "beta", "grab")
        .expect("another robot");
    book.end_removal("alpha");
    book.take(&client("skill"), "alpha", "grab")
        .expect("the removal ended");

    let refusal = book
        .begin_removal(Some(&client("director")), "alpha")
        .expect_err("another client leases the robot");
    assert_eq!(
        kind(&refusal),
        RefusalKind::RobotLeases(RobotLeasesFailureKind::Leased)
    );
    book.begin_removal(Some(&client("skill")), "alpha")
        .expect("the holder removes its robot");
    book.take(&client("skill"), "alpha", "grab")
        .expect("the holder keeps its lease during its removal");
    book.offer(&client("skill"), &["alpha".to_owned()], &client("director"))
        .unwrap();
    let refusal = book
        .take(&client("director"), "alpha", "run")
        .expect_err("an offer of a robot that leaves the stack is not taken");
    assert_eq!(kind(&refusal), RefusalKind::PreconditionFailed);
}

/// The robot `name` as the launch part of a listing gives it.
fn robot_listed(name: &str) -> FleetRobot {
    FleetRobot {
        name: name.to_owned(),
        option: "so101_sim".to_owned(),
        core_node: "cn-one".to_owned(),
        kind: daemon_config::daemon_interface::robot_leases::RobotKind::Simulated,
        clock: "sim".to_owned(),
        software: SoftwareState::Stopped,
        robot_commander: String::new(),
        instances: Vec::new(),
        contracts: Vec::new(),
    }
}

/// The launch part of a listing that gives each of `robots`.
fn launch_of(robots: &[&str]) -> FleetListing {
    FleetListing {
        robots: robots.iter().map(|robot| robot_listed(robot)).collect(),
        ..FleetListing::default()
    }
}

/// The robot `robot`, whose instances run as `processes`.
fn robot_processes(robot: &str, processes: &[&Process]) -> RobotProcesses {
    RobotProcesses {
        robot: robot.to_owned(),
        processes: processes.iter().map(|&process| process.clone()).collect(),
    }
}

/// A change as a follower reads it: its kind, its robot, and the software
/// of each robot that its listing gives.
type ChangeWithSoftware = (ChangeKind, String, Vec<(String, SoftwareState)>);

/// Each change that `follower` reads, with the software of each robot that
/// its listing gives.
fn changes_with_software(follower: &mut UnboundedReceiver<Change>) -> Vec<ChangeWithSoftware> {
    let mut read = Vec::new();
    while let Ok(change) = follower.try_recv() {
        let software = change
            .listing
            .robots
            .iter()
            .map(|robot| (robot.name.clone(), robot.software))
            .collect();
        read.push((change.kind, change.robot, software));
    }
    read
}

#[test]
fn the_join_of_a_robot_whose_processes_run_gives_it_as_running_with_no_start_of_its_own() {
    let (mut book, _goals) = book_with(&["director"]);
    let mut follower = book.follow(&client("follower"), "6").changes;
    let arm = Process::new("cn-one", "alpha_arm");
    let camera = Process::new("cn-one", "alpha_camera");

    // Each process of the copy runs before its join commits, while the
    // record of the launch does not hold the copy yet.
    book.note_process(arm.clone(), true, &[]);
    book.note_process(camera.clone(), true, &[]);
    book.set_launch(
        launch_of(&["alpha"]),
        &[robot_processes("alpha", &[&arm, &camera])],
    );
    book.note(ChangeKind::Join, "alpha");
    book.lease_joined(Some(&client("director")), "alpha");

    let running = vec![("alpha".to_owned(), SoftwareState::Running)];
    assert_eq!(
        changes_with_software(&mut follower),
        [
            (ChangeKind::Join, "alpha".to_owned(), running.clone()),
            (ChangeKind::LeaseStart, "alpha".to_owned(), running),
        ],
        "the listing of the join gives the software that runs, and no start follows"
    );
}

#[test]
fn the_join_of_a_robot_whose_process_does_not_run_gives_it_as_stopped_until_its_start() {
    let mut book = FleetBook::default();
    let mut follower = book.follow(&client("follower"), "7").changes;
    let arm = Process::new("cn-one", "alpha_arm");
    let camera = Process::new("cn-one", "alpha_camera");
    let robots = [robot_processes("alpha", &[&arm, &camera])];

    book.note_process(arm, true, &[]);
    book.set_launch(launch_of(&["alpha"]), &robots);
    book.note(ChangeKind::Join, "alpha");
    book.note_process(camera, true, &robots);

    assert_eq!(
        changes_with_software(&mut follower),
        [
            (
                ChangeKind::Join,
                "alpha".to_owned(),
                vec![("alpha".to_owned(), SoftwareState::Stopped)],
            ),
            (
                ChangeKind::SoftwareStart,
                "alpha".to_owned(),
                vec![("alpha".to_owned(), SoftwareState::Running)],
            ),
        ]
    );
}

#[test]
fn the_removal_of_a_robot_gives_the_robots_that_stay_with_their_software() {
    let mut book = FleetBook::default();
    let alpha_arm = Process::new("cn-one", "alpha_arm");
    let beta_arm = Process::new("cn-one", "beta_arm");
    let both = [
        robot_processes("alpha", &[&alpha_arm]),
        robot_processes("beta", &[&beta_arm]),
    ];
    book.note_process(alpha_arm.clone(), true, &[]);
    book.note_process(beta_arm.clone(), true, &[]);
    book.set_launch(launch_of(&["alpha", "beta"]), &both);
    let mut follower = book.follow(&client("follower"), "8").changes;

    // The removal stops the process of the copy while the record of the
    // launch still holds it, then takes the copy off the record.
    book.note_process(alpha_arm, false, &both);
    book.set_launch(
        launch_of(&["beta"]),
        &[robot_processes("beta", &[&beta_arm])],
    );
    book.note(ChangeKind::Removal, "alpha");

    assert_eq!(
        changes_with_software(&mut follower),
        [
            (
                ChangeKind::SoftwareStop,
                "alpha".to_owned(),
                vec![
                    ("alpha".to_owned(), SoftwareState::Stopped),
                    ("beta".to_owned(), SoftwareState::Running),
                ],
            ),
            (
                ChangeKind::Removal,
                "alpha".to_owned(),
                vec![("beta".to_owned(), SoftwareState::Running)],
            ),
        ]
    );
    assert_eq!(book.software_of("alpha"), None, "alpha left the stack");
}

#[test]
fn each_change_carries_its_revision_and_the_listing_after_it() {
    let (mut book, _goals) = book_with(&["director"]);
    let arm = Process::new("cn-one", "alpha_arm");
    let robots = [robot_processes("alpha", &[&arm])];
    book.set_launch(
        FleetListing {
            launcher: "desk".to_owned(),
            ..launch_of(&["alpha"])
        },
        &robots,
    );
    book.note_process(arm, true, &robots);
    book.take(&client("director"), "alpha", "run").unwrap();
    let Following {
        revision,
        listing,
        mut changes,
        ..
    } = book.follow(&client("follower"), "9");
    assert_eq!(listing.launcher, "desk", "the launch part of the listing");
    assert_eq!(listing.robots[0].software, SoftwareState::Running);
    assert_eq!(listing.leases[0].holder, "director");
    assert_eq!(
        book.check_move(&client("director"), Some("alpha")).revision,
        revision,
        "the move check reads the revision now"
    );

    // The halt and its clear, before the follower reads either: each change
    // carries the listing after it, not the listing when it is read.
    book.halt("operator");
    book.clear_halt();
    let read: Vec<(ChangeKind, u64, bool, usize)> = std::iter::from_fn(|| changes.try_recv().ok())
        .map(|change| {
            (
                change.kind,
                change.revision,
                change.listing.halted,
                change.listing.leases.len(),
            )
        })
        .collect();
    assert_eq!(
        read,
        [
            (ChangeKind::HaltStart, revision + 1, true, 1),
            (ChangeKind::LeaseEnd, revision + 2, true, 0),
            (ChangeKind::HaltEnd, revision + 3, false, 0),
        ]
    );
    assert_eq!(
        book.check_move(&client("director"), None).revision,
        revision + 3
    );
}

/// A process follows the fleet once: a later follow of the same process
/// ends the one before it, and a follow of another process of the same
/// client, such as a second command line, runs beside it.
#[test]
fn a_later_follow_of_the_same_process_replaces_the_one_before_it() {
    let mut book = FleetBook::new("v1", "cn-one");
    let first = book.follow(&client("peppy-cli"), "process-a");
    let mut second = book.follow(&client("peppy-cli"), "process-a");
    let mut beside = book.follow(&client("peppy-cli"), "process-b");
    assert!(
        first.replaced.is_cancelled(),
        "the later follow replaces it"
    );
    assert!(!second.replaced.is_cancelled());
    assert!(
        !beside.replaced.is_cancelled(),
        "another process follows too"
    );

    book.halt("operator");
    let mut first_changes = first.changes;
    assert!(
        first_changes.try_recv().is_err(),
        "the replaced follow reads no change"
    );
    for follower in [&mut second.changes, &mut beside.changes] {
        assert_eq!(changes(follower), [(ChangeKind::HaltStart, String::new())]);
    }
    assert_eq!(book.followers.len(), 2);
}
