//! Properties of the read limit of a decode:
//!
//! - A message of `W` words that holds a blob and a list of `N` objects with
//!   no field decodes exactly when the words of its segments plus its `N`
//!   items stay within `max(MIN_READ_LIMIT_WORDS, READ_WORDS_PER_MESSAGE_WORD
//!   × W)`: a decode reads each word of a segment once, and counts each item
//!   of no size as one word.

use super::{MIN_READ_LIMIT_WORDS, MessageCodec, READ_WORDS_PER_MESSAGE_WORD, message_words};
use crate::value::bytes_to_base64;
use config::node::MessageFormat;
use hegel::TestCase;
use hegel::generators as gs;
use serde_json::{Value, json};

/// The longest drawn blob: twice the length at which the read limit of its
/// message rises above `MIN_READ_LIMIT_WORDS`, so both sides of it are drawn.
const MAX_BLOB_BYTES: usize =
    2 * MIN_READ_LIMIT_WORDS / READ_WORDS_PER_MESSAGE_WORD * size_of::<capnp::Word>();

/// How far from the read limit the drawn count of items lies.
const MAX_DISTANCE_FROM_LIMIT: i64 = 3;

fn codec() -> MessageCodec {
    let format: MessageFormat = serde_json5::from_str(
        r#"{ blob: "bytes", items: { $type: "array", $items: { $type: "object" } } }"#,
    )
    .expect("the format parses");
    MessageCodec::new("read_limit", &format).expect("the format lays out")
}

/// The words a decode of the framed message `bytes` may read.
fn read_limit(bytes: &[u8]) -> usize {
    (READ_WORDS_PER_MESSAGE_WORD * message_words(bytes)).max(MIN_READ_LIMIT_WORDS)
}

/// The words of the segments of the framed message `bytes`: its words less
/// its segment table, which holds the segment count less one and the size of
/// each segment, each a 32-bit integer, padded to a whole word.
fn segment_words(bytes: &[u8]) -> usize {
    let segments_less_one = bytes[..size_of::<u32>()]
        .try_into()
        .map(u32::from_le_bytes)
        .expect("a message starts with its segment table");
    let table_bytes = size_of::<u32>() * (2 + segments_less_one as usize);
    message_words(bytes) - table_bytes.div_ceil(size_of::<capnp::Word>())
}

/// A message of a blob of `blob_bytes` zeros and `count` objects with no
/// field.
fn message(blob_bytes: usize, count: usize) -> Value {
    json!({
        "blob": bytes_to_base64(&vec![0; blob_bytes]),
        "items": vec![json!({}); count],
    })
}

#[hegel::test]
fn a_list_of_objects_with_no_field_decodes_exactly_within_the_read_limit(tc: TestCase) {
    let codec = codec();
    let blob_bytes = tc.draw(gs::integers::<usize>().max_value(MAX_BLOB_BYTES));
    // Items with no field take no space, so the message without them has
    // the words that place the count of items around the read limit.
    let without_items = codec.encode(&message(blob_bytes, 0)).expect("encodes");
    let distance = tc.draw(
        gs::integers::<i64>()
            .min_value(-MAX_DISTANCE_FROM_LIMIT)
            .max_value(MAX_DISTANCE_FROM_LIMIT),
    );
    let count = (read_limit(&without_items) - segment_words(&without_items))
        .checked_add_signed(isize::try_from(distance).expect("a short distance"))
        .expect("the limit is far above the distance");
    let bytes = codec.encode(&message(blob_bytes, count)).expect("encodes");
    let limit = read_limit(&bytes);
    let reads = segment_words(&bytes) + count;
    let decoded = codec.decode(&bytes);
    assert_eq!(
        decoded.is_ok(),
        reads <= limit,
        "{count} items, {reads} words read, read limit {limit}: {:?}",
        decoded.map(|_| "decoded")
    );
}
