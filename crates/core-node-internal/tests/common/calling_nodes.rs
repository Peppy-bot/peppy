//! Nodes that call each other through a contract and through a direct link.

use super::TEST_NODE_TAG;

pub(crate) const MOTION: &str = r#"{
    peppy_schema: "contract/v1",
    manifest: { name: "motion", tag: "v1", description: ["Moves something."] },
    interfaces: {
        topics: { emits: [{
            name: "states", description: "A test topic.", qos_profile: "sensor_data",
            message_format: { x: "f64" },
        }] },
        services: [{ name: "stop", description: "A test service." }],
    },
}"#;

/// Implements `motion` in two slots and calls it at `peers`.
pub(crate) const RELAY: &str = "relay";
/// Implements `motion` and calls each [`RELAY`] at `relays` directly.
pub(crate) const DASHBOARD: &str = "dashboard";
/// Implements `motion` and only listens to it at `peers`.
pub(crate) const LISTENER: &str = "listener";
/// Each node of a test of calls, with its manifest.
pub(crate) fn calling_nodes() -> [(&'static str, String); 3] {
    let implements = |slots: &[&str]| -> (String, String, String) {
        let each = |entry: &dyn Fn(&str) -> String| slots.iter().map(|slot| entry(slot)).collect();
        (
            each(&|slot| format!(r#"{{ name: "motion", tag: "v1", link_id: "{slot}" }},"#)),
            each(&|slot| format!(r#"{{ link_id: "{slot}", name: "states" }},"#)),
            each(&|slot| format!(r#"{{ link_id: "{slot}", name: "stop" }},"#)),
        )
    };
    let manifest = |name, slots, depends_on: &str, native: &str, topics: &str, services: &str| {
        let (implements, states, stops) = implements(slots);
        let text = format!(
            r#"{{
                peppy_schema: "node/v1",
                manifest: {{
                    name: "{name}", tag: "{TEST_NODE_TAG}", description: ["A test node."],
                    implements: [{implements}],
                    depends_on: {{ {depends_on} }},
                }},
                interfaces: {{
                    topics: {{ emits: [{states}], consumes: [{topics}] }},
                    services: {{ exposes: [{stops} {native}], consumes: [{services}] }},
                }},
                execution: {{ language: "rust", run_cmd: ["sleep", "300"] }},
            }}"#
        );
        (name, text)
    };
    let peers = r#"contracts: [{
        name: "motion", tag: "v1", link_id: "peers", cardinality: "zero_or_more",
    }]"#;
    let relays = format!(
        r#"nodes: [{{
            name: "{RELAY}", tag: "{TEST_NODE_TAG}", link_id: "relays",
            cardinality: "zero_or_more",
        }}]"#
    );
    [
        manifest(
            RELAY,
            &["left", "right"],
            peers,
            r#"{ name: "home", description: "A test service." }"#,
            "",
            r#"{ link_id: "peers", name: "stop" }"#,
        ),
        manifest(
            DASHBOARD,
            &["own"],
            &relays,
            "",
            "",
            r#"{ link_id: "relays", name: "home" }"#,
        ),
        manifest(
            LISTENER,
            &["own"],
            peers,
            "",
            r#"{ link_id: "peers", name: "states" }"#,
            "",
        ),
    ]
}
