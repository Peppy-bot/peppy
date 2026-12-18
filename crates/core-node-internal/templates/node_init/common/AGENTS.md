# Node development

## Interfaces

- Declare topics, services, actions and dependencies in `peppy.json5`. Run
  `peppy node sync .` after edits. Treat generated files under `.peppy/` as read-only.
- Use the typed `peppygen` API for each operation it covers. Declare publishers
  through `emitted_topics` and reuse them. Use the generated service handlers
  and action handles for the interfaces in the manifest.
- Use `peppylib` for runtime types and operations such as clock diagnostics.
  If a generated operation is missing, propose it in `peppygen` before writing
  a node-specific implementation.
- In Rust, run `cargo clippy --all-targets --no-deps`. For a call that needs a
  specific wire identity, such as a test publishing as a different node, put
  `#[expect(clippy::disallowed_methods, reason = "...")]` on the call and
  explain why the generated operation cannot express it.

## Time

Initialize the [instance clock](https://docs.peppy.bot/advanced_guides/system_clock/)
in setup with `peppygen::clock::init(&node_runner).await?` in Rust or
`await peppygen.clock.init(node_runner)` in Python. Give each task that waits
on `next_tick()` its own handle.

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
