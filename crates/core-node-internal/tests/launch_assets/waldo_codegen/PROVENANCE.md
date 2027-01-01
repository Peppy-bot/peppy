# waldo_codegen fixture

A launch fixture that drives the waldo simulation engine's binding
generation through a real `stack_launch`: the node's full declarative
surface, the documents its contracts resolve from, and a launcher that
deploys one engine instance. Used by
`waldo_generation_launch_child` in `tests/listen_for_launch.rs`.

Every document here is declarative. No implementation code, asset, credential
or user configuration of the engine is part of the fixture.

## Sources

| File | Copied from | Revision |
| --- | --- | --- |
| `node/peppy.json5` (`manifest`, `interfaces`, `execution.parameters`) | `private-nodes-hub` `waldo/peppy.json5` | `70088e2e5e75e69e1ec8062425e3bb955126fa6b` |
| `contracts/scene_control.json5` | `contracts-hub` `simulation/scene_control.json5` | `0666e19509dfa4bbb423a5bd11426fd69f06ce3b` |
| `contracts/object_state.json5` | `contracts-hub` `simulation/object_state.json5` | `0666e19509dfa4bbb423a5bd11426fd69f06ce3b` |
| `contracts/contact_state.json5` | `contracts-hub` `simulation/contact_state.json5` | `0666e19509dfa4bbb423a5bd11426fd69f06ce3b` |
| `contracts/sensor_readout.json5` | `contracts-hub` `simulation/sensor_readout.json5` | `0666e19509dfa4bbb423a5bd11426fd69f06ce3b` |
| `contracts/joint_link.json5` | `contracts-hub` `robot/joint_link.json5` | `39fcc05cb53fa2105a189b128cdfab9e32193f09` |
| `contracts/gripper_link.json5` | `contracts-hub` `robot/gripper_link.json5` | `39fcc05cb53fa2105a189b128cdfab9e32193f09` |
| `contracts/sim_rgb_camera_link.json5` | `contracts-hub` `cameras/sim_rgb_camera_link.json5` | `39fcc05cb53fa2105a189b128cdfab9e32193f09` |
| `contracts/sim_rgbd_camera_link.json5` | `contracts-hub` `cameras/sim_rgbd_camera_link.json5` | `39fcc05cb53fa2105a189b128cdfab9e32193f09` |
| `peppy_launcher.json5` (`sim_inst` arguments) | `launchers-hub` `openarm/fragments/waldo_engine.json5`, with the scene commander adjustment applied | `3500c1e41b45d539f8774fb4c06b33996d2196c1` |

The fixture uses the contract definitions from the Apache-2.0 licensed
repository above. It groups topics under `emits` and `consumes` from the
implementer's perspective. The node manifest keeps the engine's declarative
structure and drops the engine's own commentary.

## What the fixture changes

- `execution` names no container and no engine binary. The node is an
  ordinary host Rust node whose `build_cmd` checks the generated bindings in
  the staged copy, prints `WALDO_CODEGEN_CHECKPOINT` only when every check
  passes, and then exits nonzero so the launch fails at the build and never
  starts an instance. `run_cmd` is never reached.
- The engine's crates deploy by symlink in the staged copy, as any host
  node's do; the container build the engine ships with deploys them by copy.
  The generated sources are the same either way.
- The arms, the grippers and the cameras are the endpoint slots `arms`,
  `grippers`, `rgb_cameras` and `rgbd_cameras`, as the engine declares them
  at `private-nodes-hub` `182244ca9058d7ea5c545491cb545622897feb72`.
- `execution.parameters` declares the scene the engine opens on as `scene`,
  and the `sim_inst` arguments give it `default`. The revisions above name
  that parameter `world`, and `launchers-hub` `3500c1e` gives it
  `openarm_v2` in `openarm/openarm_v2.json5`.
