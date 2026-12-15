import asyncio
import logging

from peppygen import NodeBuilder, NodeRunner, clock
from peppygen.paired_topics.controller import joint_commands, joint_states
from peppygen.parameters import Parameters

logger = logging.getLogger(__name__)

# `robot_arm` plays the `arm` role of the `arm_link` pairing. Both
# directions of its `controller` slot live under
# `peppygen.paired_topics.controller`: it consumes `joint_commands` from and emits
# `joint_states` to whichever single controller instance is currently
# paired on the slot. Unpaired, the subscription stays silent and
# publishes go nowhere; the code does not change either way.


async def handle_commands(node_runner: NodeRunner, instance_clock: clock.PeppyClock):
    # Declare the publisher once, then publish each state on it.
    try:
        publisher = await joint_states.declare_publisher(node_runner)
    except Exception:
        logger.exception("Failed to declare joint_states publisher")
        return

    # Subscribing while unpaired is legal: the held subscription yields
    # nothing until a controller pairs, then only that controller's messages.
    try:
        subscription = await joint_commands.subscribe(node_runner)
    except Exception:
        logger.exception("Failed to subscribe to joint_commands")
        return

    # Optional: block until a controller is paired and log who it is.
    try:
        peer = await joint_commands.wait_paired(node_runner)
        print(
            f"paired with controller {peer.producer.core_node}/{peer.producer.instance_id}"
        )
    except Exception:
        logger.exception("Failed to wait for a paired controller")
        return

    # At once on a wall binding; at the first tick on a simulated domain.
    await instance_clock.started()
    while True:
        try:
            received = await subscription.next()
        except Exception:
            # Log the failure, then pause before retrying so a persistent
            # receive error does not spin the loop at full speed.
            logger.exception("Error receiving joint command")
            await asyncio.sleep(1.0)
            continue

        if received is None:
            break  # subscription closed
        peer, command = received

        # `peer` is always the paired controller's identity.
        print(
            f"command from {peer.producer.core_node}/{peer.producer.instance_id}: "
            f"target={command.target_positions} max_vel={command.max_velocity}"
        )

        # Drive the joints, then report the resulting state back to the
        # paired controller.
        try:
            await publisher.publish(
                joint_states.build_message(
                    command.target_positions,
                    [0.0, 0.0, 0.0],
                    instance_clock.now(),
                )
            )
        except Exception:
            logger.exception("Failed to publish joint state")


async def setup(_params: Parameters, node_runner: NodeRunner) -> list[asyncio.Task]:
    instance_clock = await clock.init(node_runner)
    return [asyncio.create_task(handle_commands(node_runner, instance_clock))]


def main():
    NodeBuilder().run(setup)


if __name__ == "__main__":
    main()
