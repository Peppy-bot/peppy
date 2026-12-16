use super::*;

const EXPOSED_SERVICE_EXAMPLE: &str = r#"
{
  name: "enable_camera",
  description: "A test member.",
  request_message_format: {
    enable: "bool"
  },
  response_message_format: {
    enabled: "bool",
    error_msg: {
      $type: "string",
      $optional: true
    }
  }
}
"#;

const EXPOSED_SERVICE_EXAMPLE2: &str = r#"
{
    name: "get_lidar_info",
    description: "A test member.",
    request_message_format: {
      channels: "string",
      horizontal_fov: "string",
      vertical_fov: "string",
      resolution: "string",
      frequency: "string"
    }
}
"#;

const EXPOSED_SERVICE_EXAMPLE3: &str = r#"
{
    name: "get_system_status",
    description: "A test member.",
    response_message_format: {
        healthy: "bool"
    }
}
"#;

pub(super) const SUBSCRIBED_SERVICE_EXAMPLE1: &str = r#"
{
  link_id: "uvc_camera",
  name: "enable_camera",
}
"#;

pub(super) const SUBSCRIBED_SERVICE_REQUEST_EXAMPLE1: &str = r#"
{
  enable: "bool"
}
"#;

pub(super) const SUBSCRIBED_SERVICE_RESPONSE_EXAMPLE1: &str = r#"
{
  enabled: "bool",
  error_msg: {
    $type: "string",
    $optional: true
  },
}
"#;

/// An optional struct carrying a fixed-length array, the shape a placement
/// takes.
const SUBSCRIBED_SERVICE_RESPONSE_OPTIONAL_STRUCT: &str = r#"
{
  placement: {
    $optional: true,
    position: { $type: "array", $items: "f64", $length: 3 },
    yaw: "f64"
  }
}
"#;

/// Optional `string` and `bytes` fields, each read behind the `_has`
/// presence probe of its pointer.
const SUBSCRIBED_SERVICE_RESPONSE_OPTIONAL_POINTERS: &str = r#"
{
  maybe_text: {
    $type: "string",
    $optional: true
  },
  maybe_payload: {
    $type: "bytes",
    $optional: true
  }
}
"#;

/// Optional fields below the root: a time and a fixed-length array in a
/// nested object, and a string in the object items of an array.
const NESTED_OPTIONALS: &str = r#"
{
  target: {
    $type: "object",
    timestamp: { $type: "time", $optional: true },
    orientation: { $type: "array", $items: "f64", $length: 4, $optional: true }
  },
  waypoints: {
    $type: "array",
    $items: { $type: "object", x: "f64", note: { $type: "string", $optional: true } }
  }
}
"#;

/// Optional scalars at the root, in a nested object and in the object items
/// of an array.
const OPTIONAL_SCALARS: &str = r#"
{
  max_effort: { $type: "f64", $optional: true },
  pose: { $type: "object", armed: { $type: "bool", $optional: true } },
  waypoints: {
    $type: "array",
    $items: { $type: "object", retries: { $type: "u32", $optional: true } }
  }
}
"#;

const SUBSCRIBED_SERVICE_EXAMPLE2: &str = r#"
{
    link_id: "uvc_camera",
    name: "get_camera_info",
}
"#;

// No request body for the second consumed service.
const SUBSCRIBED_SERVICE_RESPONSE_EXAMPLE2: &str = r#"
{
    card_type: "string",
    size: "string",
    interval: "string"
}
"#;

/// In the case of a service, an "exposed" service is an entity that accepts incoming requests.
#[test]
fn expose_service() {
    let service: NativeExposedService = serde_json5::from_str(EXPOSED_SERVICE_EXAMPLE).unwrap();

    let mut generator = PythonGenerator::new();
    generator.add_exposed_service(&service, None).unwrap();
    let artifacts = render_artifacts(generator.into_artifacts());
    assert_eq!(
        artifacts.len(),
        1,
        "expected a single generated artifact, got {}",
        artifacts.len()
    );
    let rendered = artifacts.into_iter().next().expect("artifact is present");

    // Response dataclass
    assert_contains_all(
        &rendered,
        &[
            "@dataclass",
            "class Response:",
            "enabled: bool",
            "error_msg: Optional[str]",
        ],
    );

    // Request structs
    assert_contains_all(
        &rendered,
        &[
            "class RequestData:",
            "class Request:",
            "instance_id: str",
            "data: RequestData",
        ],
    );

    // Imports
    assert_contains_all(
        &rendered,
        &[
            "import peppylib",
            "from dataclasses import dataclass",
            "from typing import Callable",
            "from typing import Optional",
        ],
    );

    // Handler signature (includes typed handler parameter and return type)
    assert_contains_all(
        &rendered,
        &[
            "\"enable_camera\"",
            "async def handle_requests(",
            "node_runner: peppylib.NodeRunner",
            "handler: Callable[[Request], Response | Failure]",
            ") -> None:",
        ],
    );

    // Messenger integration
    assert_contains_all(&rendered, &["peppylib.ServiceMessenger.listen("]);

    // core_node field in Request
    assert_contains_all(&rendered, &["core_node: str"]);

    // _deserialize_request function with typed signature
    assert_contains_all(
        &rendered,
        &[
            "def _deserialize_request(payload: bytes) -> RequestData:",
            "return RequestData(",
        ],
    );

    // _handle_request_payload function with typed signature
    assert_contains_all(
        &rendered,
        &[
            "async def _handle_request_payload(payload: bytes, handler: Callable[[Request], Response | Failure], core_node: str, instance_id: str) -> bytes:",
            "request_data = _deserialize_request(payload)",
            "raise Failure(FailureKind.REJECTED, f\"request does not decode: {error}\") from None",
            "request = Request(instance_id=instance_id, core_node=core_node, data=request_data)",
            "response = handler(request)",
            "if hasattr(response, \"__await__\"):",
            "response = await response",
            "except peppylib.FailureError as error:",
            "raise Failure(*error.args) from error",
            "if isinstance(response, peppylib.FailureError):",
            "raise Failure(*response.args) from None",
            "return capnp_msg.to_bytes()",
        ],
    );
    // Every failure of the handler, raised or returned, is parsed again as a
    // failure of this member: none reaches the wire as it is.
    assert_rendered!(
        !rendered.contains("except Failure:") && !rendered.contains("raise response\n"),
        &rendered,
        "expected no failure of the handler to reach the wire without a new parse"
    );

    // A native service gives the kinds of peppy only.
    assert_contains_all(
        &rendered,
        &[
            "class FailureKind(str, Enum):",
            "class Failure(peppylib.FailureError):",
            "is not a failure kind of {SERVICE_NAME}",
        ],
    );

    // _on_request wrapper inside handle_requests, which listens once and
    // answers every request on that endpoint. An endpoint per request leaves
    // a window with no queryable after each answer, where a caller with no
    // deadline is unreachable at once.
    assert_contains_all(
        &rendered,
        &[
            "async def _on_request(request_context):",
            "return await _handle_request_payload(payload, handler, core_node, instance_id)",
            "await endpoint.handle_requests(_on_request)",
        ],
    );
    assert_eq!(
        rendered
            .matches("peppylib.ServiceMessenger.listen(")
            .count(),
        1,
        "the service must listen once, not once per request; got: {rendered}"
    );
}

#[test]
fn expose_service_without_request_body() {
    let service: NativeExposedService = serde_json5::from_str(EXPOSED_SERVICE_EXAMPLE3).unwrap();

    let mut generator = PythonGenerator::new();
    generator.add_exposed_service(&service, None).unwrap();
    let rendered = render_artifacts(generator.into_artifacts())
        .into_iter()
        .next()
        .expect("artifact is present");

    // Service without request body should still have Request class for metadata
    assert_contains_all(
        &rendered,
        &["class Request:", "instance_id: str", "core_node: str"],
    );

    // But no RequestData class
    assert_rendered!(
        !rendered.contains("class RequestData"),
        &rendered,
        "expected no RequestData class when there is no request body"
    );

    // Should NOT have _deserialize_request (no request format)
    assert_rendered!(
        !rendered.contains("def _deserialize_request"),
        &rendered,
        "expected no _deserialize_request when there is no request body"
    );

    // _handle_request_payload without payload parameter, typed signature
    assert_contains_all(
        &rendered,
        &[
            "async def _handle_request_payload(handler: Callable[[Request], Response | Failure], core_node: str, instance_id: str) -> bytes:",
            "request = Request(instance_id=instance_id, core_node=core_node)",
        ],
    );

    // handler parameter in handle_requests with return type
    assert_contains_all(
        &rendered,
        &[
            "async def handle_requests(",
            "handler: Callable[[Request], Response | Failure]",
            ") -> None:",
        ],
    );

    // _on_request wrapper without payload
    assert_contains_all(
        &rendered,
        &[
            "async def _on_request(request_context):",
            "return await _handle_request_payload(handler, core_node, instance_id)",
            "await endpoint.handle_requests(_on_request)",
        ],
    );
}

#[test]
fn expose_two_services() {
    let service1: NativeExposedService = serde_json5::from_str(EXPOSED_SERVICE_EXAMPLE).unwrap();
    let service2: NativeExposedService = serde_json5::from_str(EXPOSED_SERVICE_EXAMPLE2).unwrap();

    let mut generator = PythonGenerator::new();
    generator.add_exposed_service(&service1, None).unwrap();
    generator.add_exposed_service(&service2, None).unwrap();

    let artifacts = render_artifacts(generator.into_artifacts());
    assert_eq!(
        artifacts.len(),
        2,
        "expected two generated artifacts, got {}",
        artifacts.len()
    );

    // Verify each service gets its own distinct artifact
    assert_artifact_contains(&artifacts, "\"enable_camera\"");
    assert_artifact_contains(&artifacts, "\"get_lidar_info\"");

    // Verify each artifact is self-contained and doesn't leak the other service
    let camera_rendered = artifacts
        .iter()
        .find(|a| a.contains("\"enable_camera\""))
        .expect("enable_camera artifact is present");
    let lidar_rendered = artifacts
        .iter()
        .find(|a| a.contains("\"get_lidar_info\""))
        .expect("get_lidar_info artifact is present");

    assert_contains_all(
        camera_rendered,
        &[
            "\"enable_camera\"",
            "async def handle_requests(",
            "peppylib.ServiceMessenger.listen(",
            "enable: bool",
        ],
    );
    assert!(
        !camera_rendered.contains("get_lidar_info"),
        "enable_camera artifact should not reference get_lidar_info"
    );

    assert_contains_all(
        lidar_rendered,
        &[
            "\"get_lidar_info\"",
            "async def handle_requests(",
            "peppylib.ServiceMessenger.listen(",
            "channels: str",
        ],
    );
    assert!(
        !lidar_rendered.contains("enable_camera"),
        "get_lidar_info artifact should not reference enable_camera"
    );
}

/// In the case of a service, a "subscribed" service is an entity that connects to another
/// entity to call its service.
#[test]
fn consumed_service() {
    let service: ConsumedService = serde_json5::from_str(SUBSCRIBED_SERVICE_EXAMPLE1).unwrap();
    let request_format: MessageFormat =
        serde_json5::from_str(SUBSCRIBED_SERVICE_REQUEST_EXAMPLE1).unwrap();
    let response_format: MessageFormat =
        serde_json5::from_str(SUBSCRIBED_SERVICE_RESPONSE_EXAMPLE1).unwrap();

    let mut generator = PythonGenerator::new();
    generator
        .add_consumed_service(
            &service,
            &request_format,
            &response_format,
            &native_dep("uvc_camera", "v1", "uvc_camera"),
        )
        .unwrap();
    let artifacts = render_artifacts(generator.into_artifacts());
    assert_eq!(
        artifacts.len(),
        1,
        "expected a single generated artifact, got {}",
        artifacts.len()
    );
    let rendered = artifacts.into_iter().next().expect("artifact is present");

    // Module-level constants
    assert_contains_all(&rendered, &["\"uvc_camera\"", "\"enable_camera\""]);

    // Imports
    assert_contains_all(
        &rendered,
        &[
            "import peppylib",
            "from dataclasses import dataclass",
            "from typing import Optional",
        ],
    );

    // Capnp schema loaders
    assert_contains_all(
        &rendered,
        &["import capnp", "from functools import lru_cache"],
    );

    // Request dataclass
    assert_contains_all(&rendered, &["@dataclass", "class Request:", "enable: bool"]);

    // Response dataclasses
    assert_contains_all(
        &rendered,
        &[
            "class ResponseData:",
            "enabled: bool",
            "error_msg: Optional[str]",
            "class Response:",
            "core_node: str",
            "instance_id: str",
            "data: ResponseData",
        ],
    );

    // _deserialize_response function
    assert_contains_all(
        &rendered,
        &[
            "def _deserialize_response(payload: bytes) -> ResponseData:",
            "return ResponseData(",
        ],
    );

    // Poll function signature with typed params and return type: the
    // caller passes the selected member of the slot's bound set explicitly
    // (every cardinality, `one` included). No implicit-target overload is
    // generated, and no `from_*` / `target_*` core_node or instance_id string
    // parameter appears (see assert_no_producer_identity_params).
    assert_contains_all(
        &rendered,
        &[
            "async def poll(",
            "node_runner: peppylib.NodeRunner",
            "target: peppylib.ProducerRef",
            "request: Request",
            "timeout: float",
            ") -> Response:",
        ],
    );
    topics::assert_no_producer_identity_params(&rendered);

    // The cardinality-typed module surface plus the per-call membership
    // check: this `one` slot exposes the singular, infallible
    // `bound_producer()`, never the plural accessor.
    assert_contains_all(
        &rendered,
        &[
            "LINK_ID = \"uvc_camera\"",
            "def bound_producer(node_runner: peppylib.NodeRunner) -> peppylib.ProducerRef:",
            "return node_runner.bound_producer(\"uvc_camera\")",
            "node_runner.ensure_target_bound(LINK_ID, target)",
        ],
    );
    assert!(
        !rendered.contains("def bound_producers("),
        "a `one` slot must expose only the singular accessor; got:\n{rendered}"
    );

    // Request serialization
    assert_contains_all(&rendered, &["request_payload = capnp_msg.to_bytes()"]);

    // Messenger integration, with the selected target pinned at the poll
    // call's target slot.
    assert_contains_all(
        &rendered,
        &[
            "peppylib.ServiceMessenger.poll(",
            "SERVICE_NAME,\n            target,\n            request_payload,",
        ],
    );

    // An error reply raises the member's typed `Failure`.
    assert_contains_all(
        &rendered,
        &[
            "except peppylib.FailureError as error:",
            "raise Failure(*error.args) from None",
        ],
    );

    // Response deserialization in poll body
    assert_contains_all(
        &rendered,
        &[
            "response_data = _deserialize_response(payload)",
            "return Response(",
        ],
    );
}

#[test]
fn an_absent_optional_struct_is_never_read_for_its_fixed_length_arrays() {
    // Cap'n Proto answers an unset struct with its zero value, whose
    // fixed-length array reads as empty. Checking that array's length before
    // the field's presence turns "no placement given" into a decode error.
    let service: ConsumedService = serde_json5::from_str(SUBSCRIBED_SERVICE_EXAMPLE1).unwrap();
    let request_format = empty_message_format();
    let response_format: MessageFormat =
        serde_json5::from_str(SUBSCRIBED_SERVICE_RESPONSE_OPTIONAL_STRUCT).unwrap();

    let mut generator = PythonGenerator::new();
    generator
        .add_consumed_service(
            &service,
            &request_format,
            &response_format,
            &native_dep("uvc_camera", "v1", "uvc_camera"),
        )
        .unwrap();
    let rendered = render_artifacts(generator.into_artifacts())
        .into_iter()
        .next()
        .expect("artifact is present");

    let guard = rendered
        .find("if capnp_msg._has(\"placement\"):")
        .expect("the presence check guards the read");
    let length_check = rendered
        .find("invalid fixed list length for field 'position'")
        .expect("the fixed-length array is still checked when present");
    assert!(
        guard < length_check,
        "the length check must sit inside the presence check, got:\n{rendered}"
    );
}

#[test]
fn consumed_service_optional_pointer_fields_use_has_checks() {
    let service: ConsumedService = serde_json5::from_str(SUBSCRIBED_SERVICE_EXAMPLE1).unwrap();
    let request_format = empty_message_format();
    let response_format: MessageFormat =
        serde_json5::from_str(SUBSCRIBED_SERVICE_RESPONSE_OPTIONAL_POINTERS).unwrap();

    let mut generator = PythonGenerator::new();
    generator
        .add_consumed_service(
            &service,
            &request_format,
            &response_format,
            &native_dep("uvc_camera", "v1", "uvc_camera"),
        )
        .unwrap();
    let rendered = render_artifacts(generator.into_artifacts())
        .into_iter()
        .next()
        .expect("artifact is present");

    assert_contains_all(
        &rendered,
        &[
            "maybe_text: Optional[str]",
            "maybe_payload: Optional[bytes]",
            // An absent field is not read: the presence check guards the read
            // rather than overriding its result.
            "if capnp_msg._has(\"maybeText\"):",
            "maybe_text_0 = capnp_msg.maybeText",
            "if capnp_msg._has(\"maybePayload\"):",
            "maybe_payload_1 = capnp_msg.maybePayload",
            "maybe_text_0 = None",
            "maybe_payload_1 = None",
        ],
    );
}

/// An optional field below the root is `Optional` in the dataclass of its
/// object, written only when it is not `None`, and read only when the struct
/// that holds it has it.
#[test]
fn consumed_service_nested_optional_fields_use_the_presence_of_their_own_struct() {
    let service: ConsumedService = serde_json5::from_str(SUBSCRIBED_SERVICE_EXAMPLE1).unwrap();
    let format: MessageFormat = serde_json5::from_str(NESTED_OPTIONALS).unwrap();

    let mut generator = PythonGenerator::new();
    generator
        .add_consumed_service(
            &service,
            &format,
            &format,
            &native_dep("uvc_camera", "v1", "uvc_camera"),
        )
        .unwrap();
    let rendered = render_artifacts(generator.into_artifacts())
        .into_iter()
        .next()
        .expect("artifact is present");

    assert_contains_all(
        &rendered,
        &[
            "from typing import Optional",
            "timestamp: Optional[float]",
            "orientation: Optional[list[float]]",
            "note: Optional[str]",
            "if request.target.timestamp is not None:",
            "if request.target.orientation is not None:",
            "if elem_3.note is not None:",
            "if reader_0._has(\"timestamp\"):",
            "if reader_0._has(\"orientation\"):",
            "if elem_7._has(\"note\"):",
        ],
    );
}

/// An optional scalar is `Optional` in the dataclass of its object, written
/// into the `value` of its wrapper struct only when it is not `None`, and
/// read from that `value` only when its struct has the wrapper.
#[test]
fn consumed_service_optional_scalars_use_the_value_of_their_wrapper_struct() {
    let service: ConsumedService = serde_json5::from_str(SUBSCRIBED_SERVICE_EXAMPLE1).unwrap();
    let format: MessageFormat = serde_json5::from_str(OPTIONAL_SCALARS).unwrap();

    let mut generator = PythonGenerator::new();
    generator
        .add_consumed_service(
            &service,
            &format,
            &format,
            &native_dep("uvc_camera", "v1", "uvc_camera"),
        )
        .unwrap();
    let rendered = render_artifacts(generator.into_artifacts())
        .into_iter()
        .next()
        .expect("artifact is present");

    assert_contains_all(
        &rendered,
        &[
            "from typing import Optional",
            "max_effort: Optional[float]",
            "armed: Optional[bool]",
            "retries: Optional[int]",
            "if request.max_effort is not None:",
            "capnp_msg.init(\"maxEffort\").value = request.max_effort",
            "if request.pose.armed is not None:",
            "builder_0.init(\"armed\").value = request.pose.armed",
            "if elem_1.retries is not None:",
            "eb_1.init(\"retries\").value = elem_1.retries",
            "if capnp_msg._has(\"maxEffort\"):",
            "max_effort_0 = capnp_msg.maxEffort.value",
            "if reader_1._has(\"armed\"):",
            "armed_2 = reader_1.armed.value",
            "if elem_6._has(\"retries\"):",
            "retries_7 = elem_6.retries.value",
        ],
    );
}

#[test]
fn consumed_two_services_same_node() {
    let service1: ConsumedService = serde_json5::from_str(SUBSCRIBED_SERVICE_EXAMPLE1).unwrap();
    let request_format1: MessageFormat =
        serde_json5::from_str(SUBSCRIBED_SERVICE_REQUEST_EXAMPLE1).unwrap();
    let response_format1: MessageFormat =
        serde_json5::from_str(SUBSCRIBED_SERVICE_RESPONSE_EXAMPLE1).unwrap();

    // Second service pointing to the same node
    let service2: ConsumedService = serde_json5::from_str(SUBSCRIBED_SERVICE_EXAMPLE2).unwrap();
    let empty_format = empty_message_format();
    let response_format2: MessageFormat =
        serde_json5::from_str(SUBSCRIBED_SERVICE_RESPONSE_EXAMPLE2).unwrap();

    let mut generator = PythonGenerator::new();
    generator
        .add_consumed_service(
            &service1,
            &request_format1,
            &response_format1,
            &native_dep("uvc_camera", "v1", "uvc_camera"),
        )
        .unwrap();
    generator
        .add_consumed_service(
            &service2,
            &empty_format,
            &response_format2,
            &native_dep("uvc_camera", "v1", "uvc_camera"),
        )
        .unwrap();
    let artifacts = render_artifacts(generator.into_artifacts());
    assert_eq!(
        artifacts.len(),
        2,
        "expected two generated artifacts, got {}",
        artifacts.len()
    );

    // Verify each service gets distinct artifact with correct service name
    assert_artifact_contains(&artifacts, "\"enable_camera\"");
    assert_artifact_contains(&artifacts, "\"get_camera_info\"");

    // Verify both reference the same source node
    for rendered in &artifacts {
        assert_contains_all(rendered, &["\"uvc_camera\""]);
    }

    // enable_camera has request+response: full path
    let enable_camera = artifacts
        .iter()
        .find(|a| a.contains("\"enable_camera\""))
        .expect("enable_camera artifact is present");
    assert_contains_all(
        enable_camera,
        &[
            "request: Request",
            "def _deserialize_response(payload: bytes) -> ResponseData:",
            ") -> Response:",
        ],
    );

    // get_camera_info has no request body but has response
    let camera_info = artifacts
        .iter()
        .find(|a| a.contains("\"get_camera_info\""))
        .expect("get_camera_info artifact is present");
    assert_contains_all(
        camera_info,
        &[
            "card_type: str",
            "request_payload = b\"\"",
            "def _deserialize_response(payload: bytes) -> ResponseData:",
            ") -> Response:",
        ],
    );
    assert_rendered!(
        !camera_info.contains("class Request:"),
        camera_info,
        "get_camera_info should not have Request class (no request format)"
    );
}

#[test]
fn consumed_service_without_response_payload() {
    let service: ConsumedService = serde_json5::from_str(
        r#"
        {
            link_id: "uvc_camera",
            name: "get_camera_info",
        }
        "#,
    )
    .unwrap();
    let empty_format = empty_message_format();

    let mut generator = PythonGenerator::new();
    generator
        .add_consumed_service(
            &service,
            &empty_format,
            &empty_format,
            &native_dep("uvc_camera", "v1", "uvc_camera"),
        )
        .expect("generator should allow services without response format");

    let artifacts = render_artifacts(generator.into_artifacts());
    assert_eq!(
        artifacts.len(),
        1,
        "expected single generated artifact, got {}",
        artifacts.len()
    );
    let rendered = artifacts.into_iter().next().expect("artifact is present");

    // Poll function should still be generated
    assert_contains_all(&rendered, &["peppylib.ServiceMessenger.poll("]);

    // Return type should be None
    assert_contains_all(&rendered, &["-> None:"]);

    // Empty request payload (no request format)
    assert_contains_all(&rendered, &["request_payload = b\"\""]);

    // Should NOT have Response/ResponseData classes
    assert_rendered!(
        !rendered.contains("class ResponseData"),
        &rendered,
        "expected no ResponseData class when there is no response format"
    );
    assert_rendered!(
        !rendered.contains("class Response"),
        &rendered,
        "expected no Response class when there is no response format"
    );

    // Should NOT have _deserialize_response
    assert_rendered!(
        !rendered.contains("def _deserialize_response"),
        &rendered,
        "expected no _deserialize_response when there is no response format"
    );
}
