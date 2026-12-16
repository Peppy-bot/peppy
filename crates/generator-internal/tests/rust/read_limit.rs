//! Each service has the same format on both sides. Its generated request
//! reader decodes the bytes of its generated response writer.

use crate::helpers::{
    STUB_NODE_CONFIG, generate_node_project, rename_peppygen_package, run_cargo_test,
};
use config::consts::PEPPYGEN_OUTPUT_PATH;
use config::node::NativeExposedService;
use config_test_support::{list_of_empty_items, parsed_format, test_tmp_root};
use generator::LanguageGenerator;
use serde_json::json;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use tempfile::TempDir;
use toml_edit::DocumentMut;

fn append(path: impl AsRef<Path>, source: &str) {
    let mut file = OpenOptions::new().append(true).open(path).unwrap();
    writeln!(file, "\n{source}").unwrap();
}

#[test]
fn generated_readers_bound_the_read_of_each_message() {
    let formats = [
        ("samples", json!("u8"), "42_u8"),
        ("chunks", json!("bytes"), "vec![42_u8; 512]"),
        (
            "tags",
            json!({ "$type": "array", "$items": "string" }),
            r#"vec!["camera".to_owned(), String::new()]"#,
        ),
    ];
    let temp = TempDir::new_in(test_tmp_root()).unwrap();
    let node =
        generate_node_project::<generator::RustGenerator>(&temp, STUB_NODE_CONFIG, |generator| {
            for (name, token, _) in &formats {
                let format = parsed_format(&json!({
                    "items": { "$type": "array", "$items": { "value": token } }
                }));
                let service = NativeExposedService {
                    name: (*name).to_owned(),
                    description: config::description::Description::new("A test service.").unwrap(),
                    request_message_format: Some(format.clone()),
                    response_message_format: Some(format),
                };
                generator.add_exposed_service(&service, None).unwrap();
            }
        });
    rename_peppygen_package(&node);
    let project = node.join(PEPPYGEN_OUTPUT_PATH);
    let services = project.join("src/exposed_services");
    for (name, _, value) in formats {
        append(
            services.join(format!("{name}.rs")),
            &format!(
                r"#[cfg(test)]
pub(crate) fn round_trip(count: usize) {{
    let expected = {value};
    let item = ResponseItemsItem {{ value: expected.clone() }};
    let bytes = serialize_response(Response::new(vec![item; count])).unwrap();
    let request = deserialize_request(&bytes).unwrap();
    assert_eq!(request.items.len(), count);
    assert!(request.items.iter().all(|item| item.value == expected));
}}"
            ),
        );
    }
    let message = list_of_empty_items(8_388_606);
    let at_budget = list_of_empty_items(3);
    let over_budget = list_of_empty_items(4);
    append(
        services.join("samples.rs"),
        &format!(
            r#"#[test]
fn refuses_an_amplified_list() {{
    let error = deserialize_request(&{message:?}).err().expect("the reader refuses the list");
    assert!(error.to_string().ends_with("Read limit exceeded"), "{{error}}");
}}

#[test]
fn objects_with_fields_fit_in_the_message_words() {{
    assert_eq!(deserialize_request(&{at_budget:?}).unwrap().items.len(), 3);
    let error = deserialize_request(&{over_budget:?}).unwrap_err();
    assert!(error.to_string().ends_with("more objects than its 3 words"), "{{error}}");
}}"#
        ),
    );
    append(
        project.join("src/lib.rs"),
        r"#[cfg(test)]
#[hegel::test]
fn generated_messages_round_trip(tc: hegel::TestCase) {
    use exposed_services::{chunks, samples, tags};
    use hegel::generators as gs;

    let formats: &[fn(usize)] = &[tags::round_trip, chunks::round_trip, samples::round_trip];
    let round_trip = tc.draw(gs::sampled_from(formats));
    let count = tc.draw(gs::integers::<usize>().max_value(2048));
    round_trip(count);
}",
    );
    let workspace = include_str!("../../../../Cargo.toml")
        .parse::<DocumentMut>()
        .unwrap();
    let hegel = &workspace["workspace"]["dependencies"]["hegeltest"];
    append(
        project.join("Cargo.toml"),
        &format!("[dev-dependencies]\nhegeltest = {hegel}"),
    );
    run_cargo_test(project);
}
