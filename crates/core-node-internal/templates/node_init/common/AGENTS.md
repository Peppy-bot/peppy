# Node development

## Interfaces

- Declare topics, services, actions and dependencies in `peppy.json5`. Run
  `peppy node sync .` after edits. Treat generated files under `.peppy/` as read-only.
- Use the typed `peppygen` API for each operation it covers. Declare publishers
  through `emitted_topics`. Reuse the publisher. Use the generated service handlers and action handles. For contract members,
  look under the implementation's `link_id` in the generated module.
- A contract lists the topics its implementer publishes under `topics.emits`
  and the commands it accepts under `topics.consumes`. For each contract
  dependency, a writer declares every command under `topics.emits`. A reader
  can subscribe to any subset under `topics.consumes`. The implementer
  accepts commands from one writer at a time and applies them while it holds
  the permit of `turn.try_apply()`. See
  [two-way contracts](https://docs.peppy.bot/advanced_guides/two_way_contracts/).
- Use `peppylib` for runtime types and operations such as clock diagnostics.
  If a generated operation is missing, propose it in `peppygen` before writing
  a node-specific implementation.
- In Rust, run `cargo clippy --all-targets --no-deps`. If a test needs to
  publish or send a goal as another node, put `#[expect(clippy::disallowed_methods, reason = "...")]`
  on the flagged statement and explain why the test needs that identity.

## Time

Initialize the [instance clock](https://docs.peppy.bot/advanced_guides/system_clock/)
in setup with `peppygen::clock::init(&node_runner).await?` in Rust or
`await peppygen.clock.init(node_runner)` in Python.

- Follow simulation ticks with `next_tick()` on the instance clock. Give each
  task that waits on ticks its own handle. Reserve direct clock subscriptions
  for inspecting the raw stream.
- Stamp messages with `now()` or `now_ns()`. In the publishing task, await
  `started()` before the first stamp.
- Use the instance clock's `monotonic()` for elapsed time, freshness since
  receipt and behavior deadlines. Pace behavior loops with `steps(period)` so
  they follow the simulation when it slows or pauses.
- Use the machine clock for device I/O, UI refresh, transport timeouts and
  retries. Pace device and UI loops with the steps of the wall clock.

## Tests

Extend the smoke test with the [generated harness and mocks](https://docs.peppy.bot/advanced_guides/testing/).
Synchronize on observable events. For timing tests, configure the harness as a
clock consumer and advance time with `clock.tick` across each boundary. Keep
assertions independent of host speed and wall-clock sleeps.
