#[cfg(feature = "container_e2e")]
#[path = "."]
mod container_e2e_tests {
    /// The description that each scaffolded manifest gets.
    fn node_description() -> config::description::Description {
        config::description::Description::new("A node that greets.").unwrap()
    }

    mod common;

    use common::{
        GoalEnd, NodeRunTestTimeouts, StartedCoreNode, send_logged_node_build,
        send_node_add_and_wait, send_node_build_and_wait, send_node_build_and_wait_forced,
        send_node_run_and_wait, setup_budget, start_core_node_with_real_messenger_and_timeouts,
        write_peppy_json5,
    };
    use config::node::Toolchain;
    use config::runtime::{Name as NodeName, RuntimeConfig};
    use core_node_api::encoding::{NodeBuildResult, NodeInitRequest};
    use daemon_config::consts::{DEFAULT_ALPINE_BASE_IMAGE, DEFAULT_PYTHON_BASE_IMAGE, PeppyDirs};
    use log_export::{LogExporter, LogKind};
    use node_stack::{ActionLog, Announcer, NodeStack};
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};
    use std::time::Duration;
    use tempfile::tempdir;
    use tokio::task::JoinHandle;

    /// End-to-end test: init a container node, build the container image, and
    /// start it using the real Apptainer runtime, once per toolchain.
    ///
    /// Exercises the full chain: `NodeInitRequest` (`with_container=true`) ->
    /// `node_add` (apptainer build) -> `node_run` (apptainer run).
    #[rstest::rstest]
    #[case::rust(
        "rust_e2e_node",
        "rust_e2e_instance",
        Toolchain::Cargo,
        Duration::from_mins(10)
    )]
    #[case::python(
        "python_e2e_node",
        "python_e2e_instance",
        Toolchain::Uv,
        Duration::from_mins(5)
    )]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn container_e2e_init_add_build_start(
        #[case] node_name: &str,
        #[case] instance_id: &str,
        #[case] toolchain: Toolchain,
        #[case] build_timeout: Duration,
    ) {
        const NODE_TAG: &str = "v1";

        let started = start_core_node_with_real_messenger_and_timeouts(
            Duration::from_mins(2),
            setup_budget(60),
        )
        .await;

        // Step 1: Init the node with container support
        let nodes_root = tempdir().expect("failed to create temp nodes root directory");

        // The poll panics on the error reply of a failed init.
        common::poll_core_node_with_timeout(
            &started,
            &NodeInitRequest::new(
                nodes_root.path(),
                node_name,
                node_description(),
                common::TEST_GIT_HASH,
                true,
                toolchain,
            ),
            Duration::from_secs(30),
        )
        .await;

        let node_dir = nodes_root.path().join(node_name);
        assert!(
            node_dir.join("apptainer.def").exists(),
            "init should generate apptainer.def"
        );

        // Step 2: Add the node (builds the container image).
        send_node_add_and_wait(
            &started.caller_handle,
            &started.core_node_name,
            &node_dir,
            Duration::from_secs(30),
            build_timeout,
            None,
        )
        .await
        .expect("node_add request should complete")
        .completed();

        // Step 3: Build the node (builds the container image).
        send_node_build_and_wait(
            &started.caller_handle,
            &started.core_node_name,
            node_name,
            NODE_TAG,
            Duration::from_secs(30),
            build_timeout,
            None,
        )
        .await
        .expect("node_build request should complete")
        .completed();

        // Step 4: Start the container against a real messaging endpoint.
        // This mirrors real world usage and avoids mocked ready/health responders.
        // The daemon assembles the runtime config from its own endpoint, so the
        // test only asserts that endpoint is up rather than passing it along.
        started
            .caller_handle
            .messaging_endpoint()
            .await
            .expect("honez endpoint should be available");

        let instance_plan = common::default_instance_plan(instance_id);

        let start_response = send_node_run_and_wait(
            &started.caller_handle,
            &started.core_node_name,
            instance_plan,
            node_name,
            NODE_TAG,
            &NodeRunTestTimeouts {
                goal: Duration::from_secs(30),
                result: Duration::from_secs(60),
            },
            None,
        )
        .await
        .expect("node_run action should complete");

        let log_path = start_response.accepted().log_path.clone();
        let started_instance = match start_response.end {
            GoalEnd::Completed(result) => result,
            other => panic!("node_run should complete, got {other:?}"),
        };
        assert!(
            started_instance.pid.is_some_and(|pid| pid > 0),
            "node_run should return a positive PID on success, got {:?}",
            started_instance.pid
        );

        let instance_id = NodeName::new(instance_id).expect("valid instance id");
        assert!(
            started
                .node_stack
                .find_by_instance_id(&instance_id)
                .is_some(),
            "instance should be registered in the node stack"
        );

        assert!(log_path.exists(), "log file should exist at {log_path:?}");

        let log_content =
            std::fs::read_to_string(&log_path).expect("should be able to read log file");
        assert!(
            log_content.contains("Executing apptainer run"),
            "log file should contain apptainer run command, got:\n{log_content}"
        );
        assert!(
            !log_content.contains("CodegenFingerprintRead"),
            "log file should not contain config fingerprint startup errors, got:\n{log_content}"
        );

        // The apptainer command of the instance has a scratch directory of
        // its own while its process runs. A SIGKILL gives apptainer no time
        // to remove what it wrote there, so the daemon removes the directory
        // once it has reaped the process. The directory of a later process
        // of the instance has another name.
        let scratch_dirs: Vec<PathBuf> =
            std::fs::read_dir(started.peppy_dirs.container_scratch_dir())
                .expect("the scratch directories of the container commands")
                .map(|entry| entry.expect("a scratch directory").path())
                .collect();
        let [scratch_dir] = scratch_dirs.as_slice() else {
            panic!("the running container should have one scratch directory, got {scratch_dirs:?}");
        };
        let pid = started_instance.pid.expect("the instance has a pid");
        node_stack::kill_process_group(pid);
        common::poll_until(
            Duration::from_mins(1),
            "the daemon removes the scratch directory of a container that was killed",
            || (!scratch_dir.exists()).then_some(()),
        )
        .await;
    }

    /// End-to-end test: a container build's `%post` runs with the cargo
    /// progress settings the daemon gives every build, which make cargo
    /// report a crate download while it is in flight, so a slow download
    /// does not read as an idle build. The `%post` prints them, and the build
    /// log holds what it printed.
    ///
    /// The def bootstraps from a plain alpine image, which gets no build
    /// cache, so the settings are shown to reach a build the cache leaves
    /// alone. Runs on both backends: on Linux the settings ride the
    /// apptainer process environment, on macOS the guest command into Lima.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn container_build_post_runs_with_the_cargo_progress_settings() {
        const NODE_NAME: &str = "cargo_progress_e2e_node";
        const NODE_TAG: &str = "v1";

        let started = start_core_node_with_real_messenger_and_timeouts(
            Duration::from_mins(2),
            setup_budget(60),
        )
        .await;

        let source_dir = tempdir().expect("source dir");
        write_peppy_json5(
            source_dir.path(),
            r#"{
                peppy_schema: "node/v1",
                manifest: { name: "cargo_progress_e2e_node", tag: "v1", description: ["A test node."] },
                execution: { language: "rust", container: { def_file: "apptainer.def" } }
            }"#,
        );
        std::fs::write(
            source_dir.path().join("apptainer.def"),
            format!(
                "Bootstrap: docker\nFrom: {DEFAULT_ALPINE_BASE_IMAGE}\n\n\
                 %post\n    echo \"cargo progress: $CARGO_TERM_PROGRESS_WHEN $CARGO_TERM_PROGRESS_WIDTH\"\n"
            ),
        )
        .expect("write apptainer.def");

        send_node_add_and_wait(
            &started.caller_handle,
            &started.core_node_name,
            source_dir.path(),
            Duration::from_secs(30),
            Duration::from_secs(300),
            None,
        )
        .await
        .expect("node_add request should complete")
        .completed();

        let build = send_logged_node_build(
            &started,
            NODE_NAME,
            NODE_TAG,
            Duration::from_secs(30),
            Duration::from_secs(600),
            None,
        )
        .await;
        build.end.completed();

        let log = std::fs::read_to_string(&build.log_path).expect("read the build log");
        assert!(
            log.contains("cargo progress: always 80"),
            "the build's %post must see the cargo progress settings, got:\n{log}"
        );
    }

    /// End-to-end test: a container node sees its own working directory,
    /// runtime config and key file of the data root, and nothing else of it:
    /// not the key of the command line, not the runtime config of another
    /// instance, not the configuration directory. Its runscript writes what
    /// it sees into its working directory, which the test reads while the
    /// start waits for a ready signal that this node never gives.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_container_node_sees_its_own_files_of_the_data_root_alone() {
        const NODE_NAME: &str = "data_root_view_e2e_node";
        const NODE_TAG: &str = "v1";
        const INSTANCE_ID: &str = "data_root_view_e2e_instance";

        let started = start_core_node_with_real_messenger_and_timeouts(
            Duration::from_mins(2),
            setup_budget(120),
        )
        .await;
        let command_line_key = started.peppy_dirs.command_line_key_path();
        let other_runtime_config = started.peppy_dirs.runtime_config_dir().join("other.json5");
        std::fs::create_dir_all(started.peppy_dirs.runtime_config_dir()).expect("runtime dir");
        std::fs::write(&other_runtime_config, "{}").expect("the config of another instance");
        let conf_file = started.peppy_dirs.conf_dir().join("data_root_view_e2e.txt");
        std::fs::create_dir_all(started.peppy_dirs.conf_dir()).expect("conf dir");
        std::fs::write(&conf_file, "conf").expect("a file of the configuration directory");
        assert!(
            command_line_key.exists(),
            "the daemon wrote the key of the command line"
        );

        let source_dir = tempdir().expect("source dir");
        write_peppy_json5(
            source_dir.path(),
            r#"{
                peppy_schema: "node/v1",
                manifest: { name: "data_root_view_e2e_node", tag: "v1", description: ["A test node."] },
                execution: { language: "rust", container: { def_file: "apptainer.def" } }
            }"#,
        );
        let keys = started.peppy_dirs.instance_keys_dir();
        std::fs::write(
            source_dir.path().join("apptainer.def"),
            format!(
                r#"Bootstrap: docker
From: {DEFAULT_ALPINE_BASE_IMAGE}

%runscript
    cp "$PEPPY_RUNTIME_CONFIG" observed.json5
    for file in "{}"/* "{}" "{}" "{}"; do
        if [ -r "$file" ]; then printf '%s\n' "$file"; fi
    done > view.tmp && mv view.tmp view.txt
    sleep 600
"#,
                keys.display(),
                command_line_key.display(),
                other_runtime_config.display(),
                conf_file.display(),
            ),
        )
        .expect("write apptainer.def");

        send_node_add_and_wait(
            &started.caller_handle,
            &started.core_node_name,
            source_dir.path(),
            Duration::from_secs(30),
            Duration::from_secs(300),
            None,
        )
        .await
        .expect("node_add request should complete")
        .completed();
        send_logged_node_build(
            &started,
            NODE_NAME,
            NODE_TAG,
            Duration::from_secs(30),
            Duration::from_secs(600),
            None,
        )
        .await
        .end
        .completed();

        // The start waits for a ready signal that this node never gives; the
        // runscript has written what it sees before then.
        let caller = started.caller_handle.clone();
        let core_node_name = started.core_node_name.clone();
        let run: JoinHandle<_> = tokio::spawn(async move {
            send_node_run_and_wait(
                &caller,
                &core_node_name,
                common::default_instance_plan(INSTANCE_ID),
                NODE_NAME,
                NODE_TAG,
                &NodeRunTestTimeouts {
                    goal: Duration::from_secs(30),
                    result: Duration::from_secs(300),
                },
                None,
            )
            .await
        });
        let instance_dir = started.peppy_dirs.instances_dir().join(INSTANCE_ID);
        let view = common::poll_until(
            Duration::from_mins(2),
            "the container node writes what it sees of the data root",
            || std::fs::read_to_string(instance_dir.join("view.txt")).ok(),
        )
        .await;
        run.abort();

        let observed = std::fs::read_to_string(instance_dir.join("observed.json5"))
            .expect("the container reads its own runtime config");
        let runtime: RuntimeConfig = json5::from_str(&observed).expect("read runtime config");
        let key = runtime
            .credential
            .expect("the runtime config names the instance key");
        assert_eq!(key.parent(), Some(keys.as_path()));
        let readable: Vec<_> = view.lines().map(Path::new).collect();
        assert_eq!(
            readable,
            [key.as_path()],
            "only the instance key is readable"
        );
    }

    /// The archive of [`write_orphan_archive`].
    const ORPHAN_ARCHIVE: &str = "peppy-e2e-orphan";

    /// Writes an archive that no cache entry names into the uv cache of
    /// `peppy_dirs`, and gives its directory. A prune removes it.
    fn write_orphan_archive(peppy_dirs: &PeppyDirs) -> PathBuf {
        let cache = peppy_dirs.container_build_cache_dir().join("uv-cache");
        let archive = cache.join("archive-v0").join(ORPHAN_ARCHIVE);
        std::fs::create_dir_all(&archive).expect("create the orphan archive");
        // uv checks the cache directory tag (https://bford.info/cachedir/) before pruning.
        std::fs::write(
            cache.join("CACHEDIR.TAG"),
            b"Signature: 8a477f597d28d172789f06886806bc55",
        )
        .expect("tag the uv cache");
        std::fs::write(archive.join("marker"), b"").expect("write into the orphan archive");
        archive
    }

    /// Builds `base_image` as it is into a local `.sif`, and gives its path.
    /// The node of the build is `node_name`, a Rust one, so the build neither
    /// uses nor prunes the uv cache.
    async fn build_base_image(
        started: &StartedCoreNode,
        node_name: &str,
        base_image: &str,
    ) -> PathBuf {
        const NODE_TAG: &str = "v1";
        let source_dir = tempdir().expect("base source dir");
        write_peppy_json5(
            source_dir.path(),
            &format!(
                r#"{{
                    peppy_schema: "node/v1",
                    manifest: {{ name: "{node_name}", tag: "{NODE_TAG}", description: ["A test node."] }},
                    execution: {{ language: "rust", container: {{ def_file: "apptainer.def" }} }}
                }}"#
            ),
        );
        std::fs::write(
            source_dir.path().join("apptainer.def"),
            format!("Bootstrap: docker\nFrom: {base_image}\n"),
        )
        .expect("write base apptainer.def");

        send_node_add_and_wait(
            &started.caller_handle,
            &started.core_node_name,
            source_dir.path(),
            Duration::from_secs(30),
            Duration::from_secs(300),
            None,
        )
        .await
        .expect("base node_add request should complete")
        .completed();

        let build = send_node_build_and_wait(
            &started.caller_handle,
            &started.core_node_name,
            node_name,
            NODE_TAG,
            Duration::from_secs(30),
            Duration::from_secs(600),
            None,
        )
        .await
        .expect("base node_build request should complete");
        build.completed().artifact_path.expect("an artifact")
    }

    /// End-to-end test: a Python container build runs with the uv cache. The
    /// `%post` sees the variables of the Python profile, sees the uv cache
    /// directory of the host through the bind, and writes into the cache of
    /// the host, which outlives the build. After the build, the uv of the
    /// image prunes the uv cache: an archive that no cache entry names is gone
    /// from the host. On a slow host the time limit can stop the prune: the
    /// build says so and succeeds
    /// ([`the_uv_of_a_python_image_prunes_the_uv_cache`] has no such limit).
    /// The node's apt package cache, which the `%post` writes into, is gone
    /// too.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn python_container_build_post_runs_with_the_uv_cache() {
        const NODE_NAME: &str = "uv_cache_e2e_node";
        const NODE_TAG: &str = "v1";

        let started = start_core_node_with_real_messenger_and_timeouts(
            Duration::from_mins(2),
            setup_budget(60),
        )
        .await;

        let orphan_archive = write_orphan_archive(&started.peppy_dirs);

        let source_dir = tempdir().expect("source dir");
        write_peppy_json5(
            source_dir.path(),
            r#"{
                peppy_schema: "node/v1",
                manifest: { name: "uv_cache_e2e_node", tag: "v1", description: ["A test node."] },
                execution: { language: "python", container: { def_file: "apptainer.def" } }
            }"#,
        );
        // The def names none of the variables: a def that mentions one of
        // the markers builds without the cache.
        std::fs::write(
            source_dir.path().join("apptainer.def"),
            format!(
                "Bootstrap: docker\nFrom: {DEFAULT_PYTHON_BASE_IMAGE}\n\n\
                 %post\n    env | grep -E '^(UV_|PEPPY_DOWNLOAD|PEPPY_APT)' | sort | sed 's/^/cache env: /'\n    \
                 ls /peppy-cache/uv-cache/archive-v0 | sed 's/^/cache archive: /'\n    \
                 touch /peppy-cache/downloads/written-by-post\n    \
                 touch \"$PEPPY_APT_CACHE/fetched-by-post.deb\"\n"
            ),
        )
        .expect("write apptainer.def");

        send_node_add_and_wait(
            &started.caller_handle,
            &started.core_node_name,
            source_dir.path(),
            Duration::from_secs(30),
            Duration::from_secs(300),
            None,
        )
        .await
        .expect("node_add request should complete")
        .completed();

        let build = send_logged_node_build(
            &started,
            NODE_NAME,
            NODE_TAG,
            Duration::from_secs(30),
            Duration::from_secs(600),
            None,
        )
        .await;
        build.end.completed();

        let log = std::fs::read_to_string(&build.log_path).expect("read the build log");
        let apt_archives = format!(
            "apt-cache/{}/{NODE_NAME}_{NODE_TAG}",
            std::env::consts::ARCH
        );
        let apt_cache_in_build = format!("/peppy-cache/{apt_archives}");
        assert!(
            log.contains("Container build cache: uv packages + Python interpreters + downloads"),
            "the build must announce the Python cache, got:\n{log}"
        );
        for variable in [
            "PEPPY_DOWNLOAD_CACHE=/peppy-cache/downloads",
            "UV_CACHE_DIR=/peppy-cache/uv-cache",
            "UV_LINK_MODE=copy",
            "UV_PYTHON_CACHE_DIR=/peppy-cache/uv-python",
            &format!("PEPPY_APT_CACHE={apt_cache_in_build}"),
        ] {
            assert!(
                log.contains(&format!("cache env: {variable}")),
                "the build's %post must see {variable}, got:\n{log}"
            );
        }
        assert!(
            log.contains(&format!("cache archive: {ORPHAN_ARCHIVE}")),
            "the build's %post must see the uv cache of the host, got:\n{log}"
        );
        let written = started
            .peppy_dirs
            .container_build_cache_dir()
            .join("downloads")
            .join("written-by-post");
        assert!(
            written.is_file(),
            "what %post writes into the cache must land in {}",
            written.display()
        );
        assert!(
            log.contains("Container build cache: pruning the uv cache"),
            "the build must say that it prunes the uv cache, got:\n{log}"
        );
        let pruned = log.contains("Container build cache: uv cache pruned: Removed");
        let out_of_time =
            log.contains("Container build cache: uv cache not pruned: the prune did not end in");
        assert!(
            pruned != out_of_time,
            "the build must prune the uv cache or say that the time limit stopped it, got:\n{log}"
        );
        assert!(
            out_of_time || !orphan_archive.exists(),
            "a prune that ended must remove {} from the host",
            orphan_archive.display()
        );
        // The apt package cache of a build serves the build after a failed
        // one: a build that succeeds removes it.
        let apt_cache_dir = started
            .peppy_dirs
            .container_build_cache_dir()
            .join(&apt_archives);
        assert!(
            !apt_cache_dir.exists(),
            "the successful build must remove {}",
            apt_cache_dir.display()
        );
    }

    /// End-to-end test: the uv of a Python image prunes the uv cache of the
    /// host, as the end of a Python build does. An archive that no cache entry
    /// names is gone. The prune has no time limit here, so a slow host changes
    /// nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_uv_of_a_python_image_prunes_the_uv_cache() {
        let started = start_core_node_with_real_messenger_and_timeouts(
            Duration::from_mins(2),
            setup_budget(60),
        )
        .await;
        let image =
            build_base_image(&started, "uv_prune_e2e_base", DEFAULT_PYTHON_BASE_IMAGE).await;
        let orphan_archive = write_orphan_archive(&started.peppy_dirs);
        let log_dir = tempdir().expect("log dir");
        let log = ActionLog::create(
            log_dir.path(),
            "prune.log",
            LogKind::Build,
            LogExporter::disabled(),
        )
        .expect("create the log of the prune");
        let (feedback_tx, _feedback_rx) = tokio::sync::mpsc::unbounded_channel();
        let announcer = Announcer::new(log, feedback_tx);

        node_stack::prune_uv_cache_without_time_limit(
            containers::Apptainer::new().expect("apptainer facade should init"),
            &image,
            &started.peppy_dirs,
            &announcer,
        )
        .await
        .expect("the prune should run");

        let log = std::fs::read_to_string(announcer.log().path()).expect("read the prune log");
        assert!(
            log.contains("Container build cache: uv cache pruned: Removed"),
            "the prune must remove entries and say so, got:\n{log}"
        );
        assert!(
            !orphan_archive.exists(),
            "the prune must remove {} from the host, got:\n{log}",
            orphan_archive.display()
        );
    }

    /// The script that the `%post` of a blocked zombie test build writes and
    /// runs with `sh`, so the shell that runs it carries this name in its
    /// `ps args` (one shell per in-flight build; its `sleep` child does not).
    const MARKER: &str = "PEPPY_ZOMBIE_E2E_MARKER";

    /// [`MARKER`] as a pattern whose first character sits in a bracket class,
    /// so a `grep` or `pgrep -f` for it does not match its own argv.
    fn self_excluding_marker_pattern() -> String {
        let mut rest = MARKER.chars();
        let first = rest.next().expect("the marker is not empty");
        format!("[{first}]{}", rest.as_str())
    }

    /// PIDs of the live `%post` marker processes in the build kernel.
    fn marker_pids(facade: &containers::Apptainer) -> HashSet<u32> {
        let list_markers = format!(
            "ps -eo pid=,args= | grep '{}'",
            self_excluding_marker_pattern()
        );
        let out = facade
            .guest_command(&["sh", "-c", &list_markers])
            .expect("guest_command should run");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| line.split_whitespace().next()?.parse().ok())
            .collect()
    }

    /// SIGKILLs each marker's whole (setsid-detached) process group, so the
    /// `%post` loop and its `sleep` child go together.
    fn kill_marker_groups(facade: &containers::Apptainer) {
        let kill_groups = format!(
            "for p in $(pgrep -f '{pattern}'); do \
                 g=$(ps -o pgid= -p \"$p\" 2>/dev/null | tr -d ' '); \
                 [ -n \"$g\" ] && kill -KILL -\"$g\" 2>/dev/null; \
             done; true",
            pattern = self_excluding_marker_pattern()
        );
        let _ = facade.guest_command(&["sh", "-c", &kill_groups]);
    }

    /// How `(name, tag)` stands in the stack, for failure diagnostics. A build
    /// that fails rolls its entity out of the stack entirely, so without this
    /// "the build died" and "the build never started" look identical from the
    /// waiting side.
    fn stack_stage(stack: &NodeStack, name: &str, tag: &str) -> String {
        match stack.find(name, tag) {
            Some(handle) => handle.read().stage().name().to_owned(),
            None => "rolled out of the stack by a failed build".to_owned(),
        }
    }

    /// Blocks until the build driven by `task` is inside `%post`, which is what
    /// makes the next `--force` supersede a running build rather than race its
    /// admission.
    ///
    /// The evidence is a marker process that was not already alive in `before`:
    /// a displaced build leaking its `%post` is the very thing this test hunts,
    /// so "a marker is alive" would not prove *this* build got there.
    ///
    /// A build that reaches `%post` blocks there until superseded, so a task
    /// that finishes while we wait was rejected or failed. Its error is
    /// surfaced here, because the alternative is the failure this guard was
    /// written for: the build dies, the daemon rolls the entity out of the
    /// stack, every later `--force` goal is rejected with "not in the node
    /// stack", and the test reports a timeout that names none of it.
    async fn wait_until_in_post(
        facade: &containers::Apptainer,
        stack: &NodeStack,
        name: &str,
        tag: &str,
        before: &HashSet<u32>,
        task: &mut JoinHandle<Result<GoalEnd<NodeBuildResult>, String>>,
        index: usize,
    ) -> HashSet<u32> {
        let deadline = std::time::Instant::now() + Duration::from_mins(2);
        loop {
            if task.is_finished() {
                let outcome = task.await.expect("build task should not panic");
                panic!("build {index} ended instead of blocking in `%post`: {outcome:?}");
            }
            let pids = marker_pids(facade);
            if pids.difference(before).next().is_some() {
                return pids;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "build {index} did not reach `%post` within 120s (node {name}:{tag} is {}, \
                 {} marker process(es) alive)",
                stack_stage(stack, name, tag),
                pids.len()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// `node build --force` superseding an in-flight container build must SIGKILL
    /// the displaced build's process group (apptainer + its `%post` children),
    /// not just the host `limactl`, also when the build's PGID file write loses
    /// a guest-filesystem race: a kill that skips the group leaves a zombie
    /// behind in the guest.
    ///
    /// Runs on both backends: `guest_command` queries the kernel the build runs
    /// in (the Lima guest on macOS, the host on Linux), and the assertion is the
    /// same. The race exists only on the Lima path; on Linux cancellation uses
    /// the host process group.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn container_force_build_kills_displaced_guest_build() {
        const NODE_NAME: &str = "zombie_e2e_node";
        const NODE_TAG: &str = "v1";
        // Each `--force` supersedes the prior in-flight build. The first build is
        // cold (its PGID write always succeeds), so we need several reuse builds
        // for the guest-FS race to bite at least once.
        const BUILDS: usize = 6;

        let started = start_core_node_with_real_messenger_and_timeouts(
            Duration::from_mins(2),
            setup_budget(60),
        )
        .await;

        // Same runtime the build uses, for inspecting/cleaning its processes.
        let facade = containers::Apptainer::new().expect("apptainer facade should init");

        // A run that panicked mid-chain never reached its own cleanup and left
        // its blocked `%post` processes behind. Reclaim any such leftovers up
        // front so this run counts only markers it created, instead of failing
        // on a predecessor's.
        kill_marker_groups(&facade);

        // Pull the base image once, here, into a local `.sif` the supersede
        // chain then bootstraps from. The chain cares only that each build
        // blocks in `%post`, not where its rootfs came from, and going through
        // a registry six times makes it hostage to that registry: a fetch that
        // fails takes its build's entity out of the stack with it, and every
        // later `--force` goal is then rejected. Doing it once, up front, in a
        // build whose only job is the fetch, keeps that failure legible.
        let base_sif =
            build_base_image(&started, "zombie_e2e_base", DEFAULT_ALPINE_BASE_IMAGE).await;

        // A container node whose apptainer build blocks forever in `%post`,
        // leaving a uniquely-named process (`sh /PEPPY_ZOMBIE_E2E_MARKER`, so the
        // marker shows up in `ps args`) for each in-flight build.
        let source_dir = tempdir().expect("source dir");
        write_peppy_json5(
            source_dir.path(),
            r#"{
                peppy_schema: "node/v1",
                manifest: { name: "zombie_e2e_node", tag: "v1", description: ["A test node."] },
                execution: { language: "rust", container: { def_file: "apptainer.def" } }
            }"#,
        );
        std::fs::write(
            source_dir.path().join("apptainer.def"),
            format!(
                "Bootstrap: localimage\nFrom: {}\n\n\
                 %post\n    echo 'while true; do sleep 100000; done' > /{MARKER}\n    sh /{MARKER}\n",
                base_sif.display()
            ),
        )
        .expect("write apptainer.def");

        // Stage the node (node_add does not build the image).
        send_node_add_and_wait(
            &started.caller_handle,
            &started.core_node_name,
            source_dir.path(),
            Duration::from_secs(30),
            Duration::from_secs(300),
            None,
        )
        .await
        .expect("node_add request should complete")
        .completed();

        // Fire the builds. Each blocks in `%post` (so it never returns until
        // superseded) and each `--force` supersedes the prior one, which must
        // kill the displaced build's whole process group.
        let mut tasks = Vec::new();
        let mut markers = HashSet::new();
        for i in 0..BUILDS {
            let messenger = started.caller_handle.clone();
            let core_node = started.core_node_name.clone();
            let mut task = tokio::spawn(async move {
                send_node_build_and_wait_forced(
                    &messenger,
                    &core_node,
                    NODE_NAME,
                    NODE_TAG,
                    Duration::from_secs(30),
                    Duration::from_secs(600),
                    None,
                )
                .await
            });

            markers = wait_until_in_post(
                &facade,
                &started.node_stack,
                NODE_NAME,
                NODE_TAG,
                &markers,
                &mut task,
                i,
            )
            .await;
            eprintln!(
                "[zombie-e2e] build {i} reached `%post`: live markers = {}",
                markers.len()
            );
            tasks.push(task);
        }

        // After the supersede chain, at most the final still-active build may have
        // a live marker. A displaced build whose process group is not killed
        // leaks its `%post` processes as orphans.
        //
        // The displaced build is SIGKILL'd and reaped before its successor is
        // admitted, so a healthy chain is already down to one marker by the time
        // the last build reports in; the short settle only absorbs the kernel
        // taking a moment over the last kill. A leaked `%post` is an orphaned
        // `sleep` loop that nothing will ever kill, so no settle window hides it.
        let settle = std::time::Instant::now() + Duration::from_secs(10);
        let mut live = marker_pids(&facade).len();
        while live > 1 && std::time::Instant::now() < settle {
            tokio::time::sleep(Duration::from_millis(100)).await;
            live = marker_pids(&facade).len();
        }

        // Clean up before asserting so a failure never leaks build processes.
        kill_marker_groups(&facade);
        for t in tasks {
            t.abort();
        }

        assert!(
            live <= 1,
            "after {BUILDS} `--force` rebuilds, {live} `%post` marker processes survived in \
             the build kernel; every displaced build must be SIGKILLed (expected <= 1, only \
             the active build)"
        );
    }
}
