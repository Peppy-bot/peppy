//! Writes a Cap'n Proto message straight into the buffer that the transport
//! sends.
//!
//! A message starts on the wire with its segment table, and the words of its
//! segments follow. [`WireMessage`] places its first segment right after the
//! table of a buffer sized for the whole message, so a field is written once,
//! at its place on the wire. The generated code counts the words of a message
//! with the functions of this module before it writes the first field.

use capnp::any_pointer;
use capnp::message::{Allocator, Builder, HeapAllocator};
use capnp::serialize;
use capnp::traits::FromPointerBuilder;
use std::fmt;
use std::ptr::NonNull;

const WORD_BYTES: usize = size_of::<capnp::Word>();
const WORD_BITS: usize = u64::BITS as usize;

/// The segment table of a message of one segment: the number of segments less
/// one, then the words of the segment, each a little-endian `u32`.
const SEGMENT_TABLE_BYTES: usize = 2 * SEGMENT_TABLE_ENTRY_BYTES;
const SEGMENT_TABLE_ENTRY_BYTES: usize = size_of::<u32>();

/// The most words that the 30-bit signed offset of a Cap'n Proto pointer
/// spans from any word of a segment to any other.
const MAX_SEGMENT_WORDS: usize = 1 << 29;

/// The words of a text of `bytes` bytes, which ends with a NUL on the wire.
pub const fn text_words(bytes: usize) -> usize {
    data_words(bytes + 1)
}

/// The words of `bytes` bytes of data.
pub const fn data_words(bytes: usize) -> usize {
    bytes.div_ceil(WORD_BYTES)
}

/// The words of a list of `items` scalars of `bits` bits each.
pub const fn scalar_list_words(items: usize, bits: usize) -> usize {
    (items * bits).div_ceil(WORD_BITS)
}

/// A message under construction in its wire buffer.
pub struct WireMessage {
    builder: Builder<WireAllocator>,
}

impl WireMessage {
    /// A message with room for `words` words, its root pointer included. One
    /// that takes more continues in segments of their own, which
    /// [`Self::into_bytes`] copies behind the first. The root is null until
    /// [`Self::init_root`] gives it a type.
    pub fn with_capacity(words: usize) -> Self {
        let mut builder = Builder::new(WireAllocator::with_capacity(words));
        builder.init_root::<any_pointer::Builder<'_>>();
        Self { builder }
    }

    pub fn init_root<'a, T: FromPointerBuilder<'a>>(&'a mut self) -> T {
        self.builder.init_root()
    }

    /// The bytes that go on the wire.
    pub fn into_bytes(self) -> Vec<u8> {
        let segments = self.builder.get_segments_for_output();
        let [segment] = *segments else {
            return serialize::write_message_to_words(&self.builder);
        };
        let segment_bytes = segment.len();
        self.builder
            .into_allocator()
            .into_message_of_one_segment(segment_bytes)
    }
}

impl fmt::Debug for WireMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WireMessage")
            .field("words", &self.builder.size_in_words())
            .finish_non_exhaustive()
    }
}

/// Hands out the room behind the segment table of `wire` as the first segment,
/// and heap memory for the others.
struct WireAllocator {
    wire: Vec<u8>,
    first_segment_taken: bool,
    other_segments: HeapAllocator,
}

impl WireAllocator {
    fn with_capacity(words: usize) -> Self {
        let bytes = SEGMENT_TABLE_BYTES + first_segment_words(words) * WORD_BYTES;
        Self {
            wire: vec![0; bytes],
            first_segment_taken: false,
            other_segments: HeapAllocator::new(),
        }
    }

    fn first_segment(&mut self) -> NonNull<u8> {
        NonNull::from(&mut self.wire[SEGMENT_TABLE_BYTES..]).cast()
    }

    fn first_segment_words(&self) -> u32 {
        let words = (self.wire.len() - SEGMENT_TABLE_BYTES) / WORD_BYTES;
        u32::try_from(words).expect("a segment holds at most `MAX_SEGMENT_WORDS` words")
    }

    fn into_message_of_one_segment(self, segment_bytes: usize) -> Vec<u8> {
        let segment_words = u32::try_from(segment_bytes / WORD_BYTES)
            .expect("a segment holds at most `MAX_SEGMENT_WORDS` words");
        let mut wire = self.wire;
        wire[SEGMENT_TABLE_ENTRY_BYTES..SEGMENT_TABLE_BYTES]
            .copy_from_slice(&segment_words.to_le_bytes());
        wire.truncate(SEGMENT_TABLE_BYTES + segment_bytes);
        wire
    }
}

#[expect(
    unsafe_code,
    reason = "Cap'n Proto writes a message into memory of its caller only through this trait, and \
              each safe allocator of the crate clears that memory again before it gives it back"
)]
// SAFETY: every segment is zeroed when it is handed out, valid until it is
// given back, and apart from the others:
// - the first one is the room behind the segment table of `wire`, which
//   `with_capacity` zeroes, which nothing resizes or writes while `builder`
//   holds the allocator, and which `first_segment_taken` hands out once. A move
//   of the allocator leaves the heap buffer of the `Vec` where it is.
// - the others come from `HeapAllocator`, which holds the same contract, and
//   go back to it with the pointer and the size it gave.
// The `unaligned` feature of `capnp`, which this crate enables, lifts the
// alignment rule.
unsafe impl Allocator for WireAllocator {
    fn allocate_segment(&mut self, minimum_words: u32) -> (NonNull<u8>, u32) {
        let first_segment_words = self.first_segment_words();
        if self.first_segment_taken || minimum_words > first_segment_words {
            return self.other_segments.allocate_segment(minimum_words);
        }
        self.first_segment_taken = true;
        (self.first_segment(), first_segment_words)
    }

    unsafe fn deallocate_segment(&mut self, start: NonNull<u8>, words: u32, words_used: u32) {
        if start == self.first_segment() {
            return;
        }
        // SAFETY: the caller gives back a segment of `allocate_segment`, and
        // each one apart from the first comes from `other_segments`.
        unsafe {
            self.other_segments
                .deallocate_segment(start, words, words_used);
        }
    }
}

/// The words of the first segment of a message that asks for `words`: at least
/// one, because the root pointer always lies in the first segment.
const fn first_segment_words(words: usize) -> usize {
    if words == 0 {
        1
    } else if words > MAX_SEGMENT_WORDS {
        MAX_SEGMENT_WORDS
    } else {
        words
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoding::decode_message;
    use capnp::message::ReaderSegments;
    use capnp::{data, data_list, primitive_list, text, text_list};

    const ROOT_POINTER_WORDS: usize = 1;

    /// `fill`ed in a message of `words` words.
    fn encode(words: usize, fill: impl FnOnce(any_pointer::Builder<'_>)) -> Vec<u8> {
        let mut message = WireMessage::with_capacity(words);
        fill(message.init_root());
        message.into_bytes()
    }

    /// `fill`ed in the one segment of a standard message, framed by `capnp`.
    fn framed_by_capnp(fill: impl FnOnce(any_pointer::Builder<'_>)) -> Vec<u8> {
        let mut message = Builder::new_default();
        fill(message.init_root());
        assert_eq!(message.get_segments_for_output().len(), 1);
        serialize::write_message_to_words(&message)
    }

    fn segment_count(bytes: &[u8]) -> usize {
        decode_message(bytes)
            .expect("the segment table is valid")
            .into_segments()
            .len()
    }

    /// Asserts that `fill` takes exactly `words` words behind the root
    /// pointer: a message of that capacity is the bytes that `capnp` frames,
    /// and one word less does not hold it.
    fn assert_takes(words: usize, fill: impl Fn(any_pointer::Builder<'_>), what: &str) {
        let capacity = ROOT_POINTER_WORDS + words;
        let expected = framed_by_capnp(&fill);
        assert_eq!(
            expected.len(),
            SEGMENT_TABLE_BYTES + capacity * WORD_BYTES,
            "{what} takes {words} words"
        );
        assert_eq!(encode(capacity, &fill), expected, "{what}");
        assert_eq!(
            encode(capacity + 3, &fill),
            expected,
            "{what} with words to spare"
        );
        if words > 0 {
            assert_eq!(
                segment_count(&encode(capacity - 1, &fill)),
                2,
                "{what} with one word less"
            );
        }
    }

    #[test]
    fn a_message_of_the_counted_words_is_written_in_place() {
        for length in 0..=2 * WORD_BYTES + 1 {
            let text = "x".repeat(length);
            assert_takes(
                text_words(length),
                |mut root| {
                    root.set_as::<text::Owned>(text.as_str())
                        .expect("the text is set");
                },
                &format!("a text of {length} bytes"),
            );
            let data = vec![0xA5_u8; length];
            assert_takes(
                data_words(length),
                |mut root| {
                    root.set_as::<data::Owned>(data.as_slice())
                        .expect("the data is set");
                },
                &format!("data of {length} bytes"),
            );
            let items = u32::try_from(length).expect("the length is small");
            assert_takes(
                scalar_list_words(length, 16),
                |root| {
                    root.initn_as::<primitive_list::Builder<'_, u16>>(items);
                },
                &format!("a list of {length} u16"),
            );
        }
        for items in [0, 1, 63, 64, 65, 128, 129] {
            assert_takes(
                scalar_list_words(items as usize, 1),
                |root| {
                    let mut list = root.initn_as::<primitive_list::Builder<'_, bool>>(items);
                    for index in 0..items {
                        list.set(index, true);
                    }
                },
                &format!("a list of {items} bools"),
            );
        }
    }

    #[test]
    fn a_message_whose_root_has_no_type_is_a_null_root() {
        for capacity in 0..=2 {
            let bytes = WireMessage::with_capacity(capacity).into_bytes();
            assert_eq!(bytes, framed_by_capnp(|_| {}), "{capacity} words");
        }
    }

    /// A message that outgrows its capacity spreads over more segments, and
    /// holds the same value.
    #[test]
    fn a_message_beyond_its_capacity_keeps_every_field() {
        let texts = ["a", "", "a text of more than two words"];
        let large = vec![7_u8; 100_000];
        for capacity in 0..=16 {
            let bytes = encode(capacity, |root| {
                let mut list = root.initn_as::<text_list::Builder<'_>>(3);
                for (index, text) in (0..).zip(texts) {
                    list.set(index, text);
                }
            });
            let message = decode_message(&bytes).expect("the message decodes");
            let list = message
                .get_root::<text_list::Reader<'_>>()
                .expect("the root is a list of texts");
            let read: Vec<&str> = list
                .iter()
                .map(|text| text.expect("a text").to_str().expect("UTF-8"))
                .collect();
            assert_eq!(read, texts, "a capacity of {capacity} words");

            let bytes = encode(capacity, |root| {
                let mut list = root.initn_as::<data_list::Builder<'_>>(2);
                list.set(0, &large);
                list.set(1, &large);
            });
            let message = decode_message(&bytes).expect("the message decodes");
            let list = message
                .get_root::<data_list::Reader<'_>>()
                .expect("the root is a list of data");
            assert_eq!(list.len(), 2);
            for data in list {
                assert_eq!(data.expect("data"), large, "a capacity of {capacity} words");
            }
        }
    }

    #[test]
    fn the_first_segment_holds_the_root_pointer_and_stays_addressable() {
        assert_eq!(first_segment_words(0), ROOT_POINTER_WORDS);
        assert_eq!(first_segment_words(1), 1);
        assert_eq!(first_segment_words(MAX_SEGMENT_WORDS), MAX_SEGMENT_WORDS);
        assert_eq!(first_segment_words(usize::MAX), MAX_SEGMENT_WORDS);
    }
}
