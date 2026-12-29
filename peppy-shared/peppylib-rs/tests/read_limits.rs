//! Traversal limits of the daemon and node message readers.

use config::runtime::BoundProducers;
use config_test_support::list_of_empty_items;
use core_node_api::encoding::{DatastoreGetResponse, DatastoreListEntry, DatastoreListResponse};
use hegel::TestCase;
use hegel::generators as gs;
use peppylib::encoding::binding_update::BindingUpdateRequest;
use peppylib::encoding::endpoints::NodeEndpointsResponse;
use peppylib::runtime::{AnnouncedEndpoint, EndpointBinding};

#[test]
fn daemon_and_node_refuse_an_amplified_list_before_reading_its_items() {
    let message = list_of_empty_items(8_388_606);
    assert_eq!(message.len(), 24);
    let daemon = DatastoreListResponse::decode(&message)
        .map(|_| ())
        .unwrap_err();
    let node = NodeEndpointsResponse::decode(&message)
        .map(|_| ())
        .unwrap_err();
    for error in [daemon.to_string(), node.to_string()] {
        assert!(error.ends_with("Read limit exceeded"), "{error}");
    }
}

#[hegel::test]
fn daemon_and_node_round_trip_drawn_message_formats(tc: TestCase) {
    let size = tc.draw(gs::integers::<usize>().max_value(1024 * 1024));
    let count = tc.draw(gs::integers::<usize>().max_value(32));
    let item_size = size / count.max(1);
    if tc.draw(gs::booleans()) {
        let value = DatastoreGetResponse::found(vec![42; size], "bytes", "camera");
        assert_eq!(
            DatastoreGetResponse::decode(&value.encode().unwrap()).unwrap(),
            value
        );
    } else {
        let entries = (0..count)
            .map(|i| DatastoreListEntry {
                key: format!("camera/{i}"),
                encoding: "bytes".into(),
                last_modified_by: "x".repeat(item_size),
            })
            .collect();
        let value = DatastoreListResponse::new(entries);
        assert_eq!(
            DatastoreListResponse::decode(&value.encode().unwrap()).unwrap(),
            value
        );
    }

    if tc.draw(gs::booleans()) {
        let value = BindingUpdateRequest {
            link_id: "x".repeat(size),
            sequence: tc.draw(gs::integers()),
            producers: BoundProducers::default(),
        };
        assert_eq!(
            BindingUpdateRequest::decode(&value.encode().unwrap()).unwrap(),
            value
        );
    } else {
        let endpoints = (0..count)
            .map(|i| AnnouncedEndpoint {
                label: format!("camera_{i}"),
                binding: EndpointBinding {
                    scheme: "http".into(),
                    address: ([127, 0, 0, 1], 8765).into(),
                    path: format!("/{}", "x".repeat(item_size)),
                },
            })
            .collect();
        let value = NodeEndpointsResponse::new(endpoints);
        assert_eq!(
            NodeEndpointsResponse::decode(&value.encode().unwrap()).unwrap(),
            value
        );
    }
}
