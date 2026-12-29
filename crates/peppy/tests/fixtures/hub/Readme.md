# Multi-daemon e2e repository fixture

The repository the `multi_daemon_e2e` tests resolve every node and contract
from. `FixtureRepository::create` in
`crates/peppy/tests/multi_daemon_e2e.rs` copies this tree into a temporary
directory, commits it as a git repository, and mounts it read only into every
daemon container, which reaches it as `file:///etc/peppy/fixture-hub`. Each
container's `repositories.json5` names that one repository and nothing else, so a
test run clones nothing over a network.

It is a git repository rather than an `fs` one because a launch may not place a
deployment resolved from an `fs` entry on another core node: the path names a
tree on the coordinator's filesystem. Half of these tests do exactly that
placement.

## What lives here

The identities the tests name, which include every node
`docs/src/content/docs/guides/snippets/launchers/split_compute_manipulation.json5`
deploys. That launcher is the file the `Federation` guide documents and the one
the federated tests drive, so the names, tags and interfaces here are what keep
it runnable unmodified.

| Kind | Identity | Covers |
|------|----------|--------|
| node | `uvc_camera_python_mock:v1` | the container build path (apptainer packs a SIF) |
| node | `uvc_camera_video_reconstruction_python:v1` | a second container node, placed on the peer |
| node | `my_python_robot_arm:v1` | the native build path (`uv` builds a venv) |
| node | `reactive_policy:v1` | the device of a two-way contract, plus two producer links |
| node | `deliberative_planner:v1` | the writer of that contract, and a producer link across machines |
| node | `episode_recorder:v1` | a reader of that contract, which holds up no writer |
| node | `isolation_arm:v1` | a heartbeat topic, echo and release services and a move action, each logging who it heard from |
| node | `isolation_commander:v1` | the consumer of all of them, driving its own copy's arm round by round, holding one goal per round for the gate, and logging who answered |
| node | `isolation_gate:v1` | the test's hand on the held goals: run with `verb=cancel` or `verb=release` and linked to commanders, it moves each one's held goal on |
| node | `halt_watcher:v1` | a node of a robot that follows `changes` of `robot_leases:v1` with no scope, logging each change with the halt, each lost feed, and each follow that its daemon does not answer |
| node | `hosting_simulator:v1` | one instance that offers a limb of each robot that attaches at a named endpoint, publishing while the limb has a reader and logging when it works, when it rests and who moves it |
| node | `hosted_rig:v1` | a robot of that simulator, on any machine: attaches, then reads and moves its own limb, logging the limb behind every answer |
| node | `relay_station:v1` | one contract offered in two slots and consumed by the same node, whose service calls a launch may chain across machines but not close into a circle |
| node | `driven_limb:v1` | a limb that reports a value of its own and logs each setpoint it takes with the writer behind it |
| node | `limb_driver:v1` | the one writer of every limb on a slot of any number, on any machine: it logs its set and sends each limb its own positions back |
| node | `set_watch:v1` | a slot of arms and a slot of limbs that copies grow and shrink, logging both sets and the first message of each member |
| contract | `rgb_camera:v1` | the camera role two nodes consume by contract |
| contract | `robot_attachment:v1` | the goal that hosts a robot while it runs |
| contract | `limb_motion:v1` | the topic, the service and the action of one limb |
| contract | `relay:v1` | the service that the relay stations answer and call |
| contract | `deliberation:v1` | the two-way contract between a planner and the executor it writes to |
| contract | `joint_link:v1` | the two-way contract between a limb and the node that drives it |

Every node is a mock. None of them controls hardware, runs a model, or writes a
dataset; what they do is carry messages over every slot kind the tests assert on
and print a line when they do. The log lines the tests wait for are part of that
contract, so changing one means changing the test that reads it.

## What a test run still fetches

Building a node resolves `pycapnp` and the build backends from PyPI, and the two
container definitions bootstrap their base image from a registry. That image is
pinned by digest for the same reason this fixture exists. Nothing else leaves the
machine.

## Adding an item

Write it under `nodes/` or `contracts/`, then declare it in
`peppy_repository.json5`. That file is the repository index, and a refresh reads
it rather than walking the tree, so an item missing from it does not exist as far
as any daemon is concerned.

The nodes deliberately ship no `uv.lock`. A lockfile here would pin
`peppylib==<generator crate version>+peppy` and go stale on the next version
bump, and it would have to be regenerated through a peppy build to be written at
all.
