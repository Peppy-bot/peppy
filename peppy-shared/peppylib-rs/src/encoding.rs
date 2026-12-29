pub mod binding_update;
pub mod endpoints;
pub mod health;
pub mod observation_update;
pub mod peer_update;
pub mod ready;
pub mod slot_update;
mod wire_message;

use crate::error::Result;
use crate::types::Payload;

/// Generates an empty Cap'n Proto message struct with `new()`, `encode()`, `decode()`,
/// and `Default` implementations.
macro_rules! capnp_empty_message {
    ($name:ident, $builder:path, $reader:path) => {
        #[derive(Debug, Clone, PartialEq, Eq)]
        pub struct $name {}

        impl $name {
            pub fn new() -> Self {
                Self {}
            }

            pub fn encode(&self) -> $crate::error::Result<$crate::types::Payload> {
                let mut builder = ::capnp::message::Builder::new_default();
                {
                    let _ = builder.init_root::<$builder>();
                }
                $crate::encoding::encode_message(&builder)
            }

            pub fn decode(data: &[u8]) -> $crate::error::Result<Self> {
                let reader = $crate::encoding::decode_message(data)?;
                let _ = reader
                    .get_root::<$reader>()
                    .map_err(|e| $crate::error::Error::Deserialization(e.to_string()))?;
                Ok(Self {})
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }
    };
}

use capnp::message::{Builder, HeapAllocator};
use capnp::serialize;
pub(crate) use capnp_empty_message;
pub use core_node_api::encoding::reader_options;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
pub use wire_message::{WireMessage, data_words, scalar_list_words, text_words};

const NANOS_PER_SEC: u32 = 1_000_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapnpTimestamp {
    pub sec: i64,
    pub nsec: u32,
}

pub fn convert_time(timestamp: SystemTime) -> CapnpTimestamp {
    match timestamp.duration_since(UNIX_EPOCH) {
        Ok(duration) => CapnpTimestamp {
            sec: i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
            nsec: duration.subsec_nanos(),
        },
        Err(err) => {
            let duration = err.duration();
            // The whole seconds before the epoch, as a negative count.
            let sec = 0_i64.saturating_sub_unsigned(duration.as_secs());
            let nanos = duration.subsec_nanos();

            if nanos == 0 {
                CapnpTimestamp { sec, nsec: 0 }
            } else {
                CapnpTimestamp {
                    sec: sec - 1,
                    nsec: NANOS_PER_SEC - nanos,
                }
            }
        }
    }
}

pub fn convert_time_from_capnp(timestamp: CapnpTimestamp) -> SystemTime {
    debug_assert!(timestamp.nsec < NANOS_PER_SEC);

    // The distance of the whole seconds from the epoch, on its two sides.
    let secs_from_epoch = timestamp.sec.unsigned_abs();
    if timestamp.sec >= 0 {
        UNIX_EPOCH + Duration::new(secs_from_epoch, timestamp.nsec)
    } else if timestamp.nsec == 0 {
        UNIX_EPOCH - Duration::new(secs_from_epoch, 0)
    } else {
        UNIX_EPOCH - Duration::new(secs_from_epoch - 1, NANOS_PER_SEC - timestamp.nsec)
    }
}

/// A Peppy encoder writes at most one object with fields per word across
/// all its lists. Each such object occupies at least one word on the wire.
#[derive(Debug)]
pub struct ObjectBudget {
    message_words: usize,
    remaining: usize,
}

impl ObjectBudget {
    pub fn of_message(bytes: &[u8]) -> Self {
        let words = bytes.len() / size_of::<capnp::Word>();
        Self {
            message_words: words,
            remaining: words,
        }
    }

    /// Charges a list of objects with fields before allocating its items.
    pub fn take(&mut self, count: u32, name: &str) -> std::result::Result<(), String> {
        let Some(remaining) = self.remaining.checked_sub(count as usize) else {
            return Err(format!(
                "invalid list for field '{name}': with its {count} objects, the lists of the \
                 message hold more objects than its {} words",
                self.message_words
            ));
        };
        self.remaining = remaining;
        Ok(())
    }
}

/// Encode a Cap'n Proto message builder into bytes. Crate-internal: used by the
/// [`capnp_empty_message!`] macro and the action cancel-ack codec.
pub(crate) fn encode_message(message: &Builder<HeapAllocator>) -> Result<Payload> {
    let mut buffer = Vec::new();
    serialize::write_message(&mut buffer, message)
        .map_err(|e| crate::error::Error::Serialization(e.to_string()))?;
    Ok(Payload::from(buffer))
}

/// Decode bytes into a Cap'n Proto message reader over `data` itself: the
/// segments are read in place, not copied out first. Crate-internal: used
/// by the [`capnp_empty_message!`] macro and the action cancel-ack codec.
pub(crate) fn decode_message(
    mut data: &[u8],
) -> Result<capnp::message::Reader<serialize::BufferSegments<&[u8]>>> {
    let options = reader_options(data);
    serialize::read_message_from_flat_slice(&mut data, options)
        .map_err(|e| crate::error::Error::Deserialization(e.to_string()))
}

/// A producer address from its two text fields, each held to the wire's own
/// segment rule, so a delivery naming a producer no subscription can address
/// is refused here, where the daemon hears the refusal.
pub(crate) fn read_producer(
    core_node: ::capnp::Result<::capnp::text::Reader<'_>>,
    instance_id: ::capnp::Result<::capnp::text::Reader<'_>>,
    codec: &str,
    names: (&str, &str),
) -> Result<config::runtime::ProducerRef> {
    let segment = |field, name: &str| -> Result<String> {
        let text = read_text(field, codec, name)?;
        text.parse::<pmi::Segment>()
            .map_err(|e| field_error(codec, name, e))?;
        Ok(text)
    };
    Ok(config::runtime::ProducerRef::new(
        segment(core_node, names.0)?,
        segment(instance_id, names.1)?,
    ))
}

/// A slot's `link_id` from its text field, held to the wire's `link_id` rule.
pub(crate) fn read_link_id(
    field: ::capnp::Result<::capnp::text::Reader<'_>>,
    codec: &str,
    name: &str,
) -> Result<String> {
    let text = read_text(field, codec, name)?;
    pmi::Segment::try_link_id(&text).map_err(|e| field_error(codec, name, e))?;
    Ok(text)
}

/// Reads a capnp text field into an owned `String`, labeling errors with the
/// owning codec and schema field name. Crate-internal: shared by the framework
/// service codecs (`peer_update`, `observation_update`, `binding_update`).
pub(crate) fn read_text(
    field: ::capnp::Result<::capnp::text::Reader<'_>>,
    codec: &str,
    name: &str,
) -> Result<String> {
    field
        .map_err(|e| field_error(codec, name, e))?
        .to_str()
        .map(str::to_owned)
        .map_err(|e| {
            crate::error::Error::Deserialization(format!("{codec} field `{name}` not UTF-8: {e}"))
        })
}

/// The refusal of a delivery whose field `name` of `codec` fails to read or
/// breaks a wire rule. Every framework service codec labels its field errors
/// this way.
fn field_error(codec: &str, name: &str, error: impl std::fmt::Display) -> crate::error::Error {
    crate::error::Error::Deserialization(format!("{codec} field `{name}`: {error}"))
}

#[cfg(test)]
mod tests {
    use super::{CapnpTimestamp, convert_time, convert_time_from_capnp};
    use std::time::{Duration, UNIX_EPOCH};

    /// Every timestamped wire message round-trips through these two functions, so
    /// the conversion must be exactly invertible across the epoch boundary. The
    /// table is deterministic (no `SystemTime::now()`), and each case names the
    /// branch it exercises.
    #[test]
    fn convert_time_round_trips_across_the_epoch_boundary() {
        let cases = [
            ("epoch", UNIX_EPOCH),
            ("epoch + sub-second", UNIX_EPOCH + Duration::new(0, 500)),
            (
                "realistic 2023 instant",
                UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_789),
            ),
            (
                "pre-epoch, sub-second",
                UNIX_EPOCH - Duration::new(0, 500_000_000),
            ),
            ("pre-epoch, exact second", UNIX_EPOCH - Duration::new(3, 0)),
            (
                "pre-epoch, second + nanos",
                UNIX_EPOCH - Duration::new(2, 250_000_000),
            ),
        ];

        for (label, original) in cases {
            let restored = convert_time_from_capnp(convert_time(original));
            assert_eq!(restored, original, "round-trip failed for {label}");
        }
    }

    #[test]
    fn convert_time_encodes_post_epoch_fields_directly() {
        let ts = convert_time(UNIX_EPOCH + Duration::new(10, 250));
        assert_eq!(ts, CapnpTimestamp { sec: 10, nsec: 250 });
    }

    #[test]
    fn convert_time_borrows_into_the_previous_second_for_sub_second_pre_epoch() {
        // 0.5s before the epoch: the seconds field rolls back one extra second
        // and the nanos carry the complement, so the pair still sums to -0.5s.
        let ts = convert_time(UNIX_EPOCH - Duration::new(0, 500_000_000));
        assert_eq!(
            ts,
            CapnpTimestamp {
                sec: -1,
                nsec: 500_000_000
            }
        );
    }

    #[test]
    fn convert_time_keeps_whole_seconds_for_exact_pre_epoch_second() {
        // An exact second before the epoch has no nanos to borrow, so the
        // nsec==0 branch keeps the seconds field at the negated whole second.
        let ts = convert_time(UNIX_EPOCH - Duration::new(3, 0));
        assert_eq!(ts, CapnpTimestamp { sec: -3, nsec: 0 });
    }
}
