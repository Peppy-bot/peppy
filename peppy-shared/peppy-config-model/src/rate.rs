//! The rate at which a producer publishes a topic.
//!
//! A topic declares its rate as `rate_hz`. The daemon measures the rate of
//! each topic of a running stack and flags a topic whose measured rate is
//! below the declared one. A topic that declares no rate is not checked.
//!
//! The rate of a topic comes from the first of these that states one: the
//! launcher, for one instance ([`TopicRateOverrides`]); the `topics.emits`
//! entry of the node; the contract or the pairing document that declares the
//! topic.

use serde::{Deserialize, Deserializer, Serialize, de};
use std::fmt;
use std::time::Duration;

/// A declared rate in hertz: a number from [`RateHz::MIN_HZ`] to
/// [`RateHz::MAX_HZ`]. It serializes as that number.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(transparent)]
pub struct RateHz(f64);

/// Sound because a rate is never `NaN`, the one `f64` that is not equal to
/// itself.
impl Eq for RateHz {}

impl RateHz {
    /// The lowest rate: one message in a thousand million seconds, about 32
    /// years.
    pub const MIN_HZ: f64 = 1e-9;
    /// The highest rate: one message each nanosecond, the shortest time a
    /// [`Duration`] tells apart.
    pub const MAX_HZ: f64 = 1e9;

    /// The rate of `hz` hertz, refused when `hz` is not a number from
    /// [`Self::MIN_HZ`] to [`Self::MAX_HZ`].
    pub fn new(hz: f64) -> Result<Self, RateOutOfRange> {
        if (Self::MIN_HZ..=Self::MAX_HZ).contains(&hz) {
            return Ok(Self(hz));
        }
        Err(RateOutOfRange {
            written: hz.to_string(),
        })
    }

    pub const fn get(self) -> f64 {
        self.0
    }

    /// The time between two messages at this rate: from one nanosecond to a
    /// thousand million seconds, which a [`Duration`] holds.
    pub fn period(self) -> Duration {
        Duration::from_secs_f64(1.0 / self.0)
    }
}

impl fmt::Display for RateHz {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} Hz", self.0)
    }
}

/// A measured rate in hertz: a finite number from zero up. A topic that
/// publishes nothing has the rate zero. It serializes as that number.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(transparent)]
pub struct MeasuredHz(f64);

/// Sound because a measured rate is never `NaN`, the one `f64` that is not
/// equal to itself.
impl Eq for MeasuredHz {}

impl MeasuredHz {
    /// A topic that publishes nothing.
    pub const ZERO: Self = Self(0.0);

    /// The measured rate of `hz` hertz, refused when `hz` is not a finite
    /// number from zero up.
    pub fn new(hz: f64) -> Result<Self, NotAMeasuredRate> {
        if hz.is_finite() && hz >= 0.0 {
            return Ok(Self(hz));
        }
        Err(NotAMeasuredRate {
            written: hz.to_string(),
        })
    }

    /// The rate of `count` messages in `elapsed_ns` nanoseconds. `None` when
    /// no time elapsed, which gives no rate.
    #[expect(
        clippy::cast_precision_loss,
        reason = "a count of messages and a time in nanoseconds of one window are far below \
                  the 2^53 a float holds exactly"
    )]
    pub fn of(count: u64, elapsed_ns: u64) -> Option<Self> {
        if elapsed_ns == 0 {
            return None;
        }
        Self::new(count as f64 * 1e9 / elapsed_ns as f64).ok()
    }

    pub const fn get(self) -> f64 {
        self.0
    }

    /// Whether this rate is below `fraction` of `declared`.
    pub fn is_below(self, fraction: f64, declared: RateHz) -> bool {
        self.0 < fraction * declared.get()
    }
}

impl fmt::Display for MeasuredHz {
    /// The rate with three significant digits, or as a whole number from
    /// 100 Hz up: what a person compares with a declared rate, for a slow
    /// topic as for a fast one.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} Hz", three_significant_digits(self.0))
    }
}

/// `hz`, a finite number from zero up, rounded to three significant digits,
/// or to a whole number when it has three digits or more before the point.
fn three_significant_digits(hz: f64) -> f64 {
    if hz == 0.0 {
        return 0.0;
    }
    // The digits before the point: 1 for a number from 1 up to 10, 0 or
    // below for a number below 1.
    let digits_before_point = hz.log10().floor() + 1.0;
    let decimals = (3.0 - digits_before_point).max(0.0);
    let scale = 10f64.powf(decimals);
    (hz * scale).round() / scale
}

impl<'de> Deserialize<'de> for MeasuredHz {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(f64::deserialize(deserializer)?).map_err(de::Error::custom)
    }
}

/// A number that is not a finite number of hertz from zero up.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("a measured rate is a finite number of hertz from zero up, got {written}")]
pub struct NotAMeasuredRate {
    written: String,
}

/// A written rate that is not a number of hertz from [`RateHz::MIN_HZ`] to
/// [`RateHz::MAX_HZ`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "a rate is a number of hertz above zero, from {min} to {max}, got {written}",
    min = RateHz::MIN_HZ,
    max = RateHz::MAX_HZ
)]
pub struct RateOutOfRange {
    written: String,
}

/// The rate a launcher states for one topic an instance emits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TopicRateOverride {
    /// The `link_id` of the `topics.emits` entry of the node, or none for a
    /// topic the node declares itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_id: Option<String>,
    /// The name of the topic in that entry.
    pub name: String,
    pub rate_hz: RateHz,
}

impl TopicRateOverride {
    /// Whether this rate is for the `topics.emits` entry `(link_id, name)`.
    pub fn is_for(&self, link_id: Option<&str>, name: &str) -> bool {
        self.link_id.as_deref() == link_id && self.name == name
    }

    /// The topic as a message names it.
    pub fn topic_label(&self) -> String {
        emitted_topic_label(self.link_id.as_deref(), &self.name)
    }
}

/// The `topics.emits` entry `(link_id, name)` as a message names it: its
/// name, with the `link_id` of the entry when it has one.
pub(crate) fn emitted_topic_label(link_id: Option<&str>, name: &str) -> String {
    match link_id {
        Some(link_id) => format!("`{name}` (link_id `{link_id}`)"),
        None => format!("`{name}`"),
    }
}

/// The rates a launcher states for the topics one instance emits: at most
/// one for each topic. Each one takes the place of the rate the node, the
/// contract or the pairing declares for that topic.
///
/// The list keeps the order the launcher writes it in, which says nothing:
/// two lists are equal when they state the same rate for the same topics.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(transparent)]
pub struct TopicRateOverrides(Vec<TopicRateOverride>);

impl PartialEq for TopicRateOverrides {
    /// Neither list states two rates for one topic, so two lists of one
    /// length in which each rate of one is a rate of the other are equal.
    fn eq(&self, other: &Self) -> bool {
        self.0.len() == other.0.len()
            && self.0.iter().all(|rate| {
                other.rate_of(rate.link_id.as_deref(), &rate.name) == Some(rate.rate_hz)
            })
    }
}

impl Eq for TopicRateOverrides {}

impl TopicRateOverrides {
    /// The rates `rates`, refused when two of them are for one topic.
    pub fn new(rates: Vec<TopicRateOverride>) -> Result<Self, DuplicateTopicRate> {
        for (index, rate) in rates.iter().enumerate() {
            let earlier = &rates[..index];
            if earlier
                .iter()
                .any(|other| other.is_for(rate.link_id.as_deref(), &rate.name))
            {
                return Err(DuplicateTopicRate {
                    topic: rate.topic_label(),
                });
            }
        }
        Ok(Self(rates))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &TopicRateOverride> {
        self.0.iter()
    }

    /// The rate stated for the `topics.emits` entry `(link_id, name)`, when
    /// one is.
    pub fn rate_of(&self, link_id: Option<&str>, name: &str) -> Option<RateHz> {
        self.0
            .iter()
            .find(|rate| rate.is_for(link_id, name))
            .map(|rate| rate.rate_hz)
    }
}

/// Two rates stated for one topic of an instance.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("the topic {topic} has two rates: state one `rate_hz` for a topic")]
pub struct DuplicateTopicRate {
    topic: String,
}

impl<'de> Deserialize<'de> for TopicRateOverrides {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(Vec::deserialize(deserializer)?).map_err(de::Error::custom)
    }
}

impl<'de> Deserialize<'de> for RateHz {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(WrittenRate)
    }
}

/// Reads a rate from the number it is written as, whole or not.
pub(crate) struct WrittenRate;

impl de::Visitor<'_> for WrittenRate {
    type Value = RateHz;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a rate: a number of hertz above zero")
    }

    fn visit_f64<E: de::Error>(self, hz: f64) -> Result<RateHz, E> {
        RateHz::new(hz).map_err(E::custom)
    }

    fn visit_u64<E: de::Error>(self, hz: u64) -> Result<RateHz, E> {
        self.visit_f64(whole_hz(hz))
    }

    fn visit_i64<E: de::Error>(self, hz: i64) -> Result<RateHz, E> {
        self.visit_f64(whole_hz(hz))
    }
}

/// A rate written as the whole number `hz`, as the number a [`RateHz`] is
/// made of. A whole number too large for a float to hold exactly is far
/// above [`RateHz::MAX_HZ`], and is refused as the float nearest to it.
#[expect(
    clippy::cast_precision_loss,
    reason = "a whole number that loses precision is above the highest rate, and is refused as \
              the float nearest to it"
)]
fn whole_hz(hz: impl Into<i128>) -> f64 {
    hz.into() as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(written: &str) -> Result<RateHz, String> {
        serde_json5::from_str(written).map_err(|error| error.to_string())
    }

    fn rate(hz: f64) -> RateHz {
        RateHz::new(hz).expect("a rate above zero")
    }

    #[test]
    fn a_whole_or_a_fractional_number_above_zero_is_a_rate() {
        assert_eq!(parse("100"), Ok(rate(100.0)));
        assert_eq!(parse("29.97"), Ok(rate(29.97)));
        assert_eq!(parse("0.2"), Ok(rate(0.2)));
        assert_eq!(parse("1e3"), Ok(rate(1000.0)));
    }

    #[test]
    fn zero_a_negative_number_and_a_number_that_is_not_finite_are_refused() {
        for written in ["0", "0.0", "-5", "-0.5", "Infinity", "-Infinity", "NaN"] {
            let error = parse(written).expect_err(written);
            assert!(
                error.contains(
                    "a rate is a number of hertz above zero, from 0.000000001 to 1000000000"
                ),
                "{written}: {error}"
            );
        }
        assert_eq!(
            RateHz::new(-5.0).expect_err("a negative rate").to_string(),
            "a rate is a number of hertz above zero, from 0.000000001 to 1000000000, got -5"
        );
    }

    /// A rate has a period that a `Duration` holds: the lowest and the
    /// highest rate are accepted, and a rate past either one is refused, a
    /// whole number too large for a float included.
    #[test]
    fn a_rate_is_from_one_message_in_a_thousand_million_seconds_to_one_each_nanosecond() {
        assert_eq!(parse("1e-9"), Ok(rate(RateHz::MIN_HZ)));
        assert_eq!(parse("1e9"), Ok(rate(RateHz::MAX_HZ)));
        assert_eq!(parse("1000000000"), Ok(rate(RateHz::MAX_HZ)));
        for written in ["0.9e-9", "1e-20", "5e-324", "1000000001", "1e19", "1e300"] {
            let error = parse(written).expect_err(written);
            assert!(
                error.contains("a rate is a number of hertz"),
                "{written}: {error}"
            );
        }
        // JSON5 itself refuses a whole number above the 64 bits it reads.
        parse("10000000000000000000").expect_err("a whole number above 64 bits");
    }

    #[test]
    fn the_period_of_a_rate_is_the_time_between_two_messages() {
        assert_eq!(rate(100.0).period(), Duration::from_millis(10));
        assert_eq!(rate(0.2).period(), Duration::from_secs(5));
        assert_eq!(rate(RateHz::MAX_HZ).period(), Duration::from_nanos(1));
        // The longest period, to the precision of a float.
        let longest = rate(RateHz::MIN_HZ).period();
        assert!(
            Duration::from_secs(999_999_999) < longest
                && longest <= Duration::from_secs(1_000_000_000),
            "{longest:?}"
        );
    }

    /// The plan of an instance travels as JSON5, which writes a float that is
    /// a whole number with no point: each rate reads back as itself.
    #[test]
    fn each_rate_reads_back_from_json5() {
        for hz in [RateHz::MIN_HZ, 0.07, 29.97, 100.0, RateHz::MAX_HZ] {
            let written = serde_json5::to_string(&rate(hz)).expect("a written rate");
            assert_eq!(parse(&written), Ok(rate(hz)), "{written}");
        }
    }

    #[test]
    fn a_value_that_is_not_a_number_is_refused() {
        for written in ["\"100\"", "true", "null", "[100]", "{hz: 100}"] {
            let error = parse(written).expect_err(written);
            assert!(error.contains("a rate"), "{written}: {error}");
        }
    }

    #[test]
    fn a_rate_serializes_as_its_number() {
        assert_eq!(serde_json::to_string(&rate(100.0)).unwrap(), "100.0");
        assert_eq!(serde_json::to_string(&rate(29.97)).unwrap(), "29.97");
        let written = serde_json::to_string(&rate(0.2)).unwrap();
        assert_eq!(serde_json::from_str::<RateHz>(&written).unwrap(), rate(0.2));
    }

    #[test]
    fn a_rate_displays_with_its_unit() {
        assert_eq!(rate(100.0).to_string(), "100 Hz");
        assert_eq!(rate(29.97).to_string(), "29.97 Hz");
    }

    fn measured(hz: f64) -> MeasuredHz {
        MeasuredHz::new(hz).expect("a rate from zero up")
    }

    #[test]
    fn a_measured_rate_is_a_finite_number_from_zero_up() {
        assert_eq!(measured(0.0), MeasuredHz::ZERO);
        assert_eq!(measured(31.25).get(), 31.25);
        for hz in [-0.1, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            MeasuredHz::new(hz).expect_err("no measured rate");
        }
        assert_eq!(
            MeasuredHz::new(-2.0).expect_err("negative").to_string(),
            "a measured rate is a finite number of hertz from zero up, got -2"
        );
    }

    #[test]
    fn a_measured_rate_is_a_count_over_a_time() {
        assert_eq!(MeasuredHz::of(500, 5_000_000_000), Some(measured(100.0)));
        assert_eq!(MeasuredHz::of(0, 5_000_000_000), Some(MeasuredHz::ZERO));
        assert_eq!(MeasuredHz::of(1, 4_000_000_000), Some(measured(0.25)));
        assert_eq!(MeasuredHz::of(10, 0), None, "no time gives no rate");
    }

    #[test]
    fn a_measured_rate_compares_with_a_fraction_of_a_declared_one() {
        let declared = rate(100.0);
        assert!(measured(74.9).is_below(0.75, declared));
        assert!(!measured(75.0).is_below(0.75, declared));
        assert!(measured(84.9).is_below(0.85, declared));
        assert!(!measured(85.0).is_below(0.85, declared));
        assert!(MeasuredHz::ZERO.is_below(0.75, declared));
    }

    #[test]
    fn a_measured_rate_round_trips() {
        let written = serde_json::to_string(&measured(31.25)).unwrap();
        assert_eq!(written, "31.25");
        assert_eq!(
            serde_json::from_str::<MeasuredHz>(&written).unwrap(),
            measured(31.25)
        );
        serde_json::from_str::<MeasuredHz>("-1.0").expect_err("a negative rate");
    }

    /// Three significant digits tell a slow topic from a silent one, and a
    /// measured rate from the declared rate it is just below.
    #[test]
    fn a_measured_rate_displays_with_three_significant_digits() {
        for (hz, shown) in [
            (0.0, "0 Hz"),
            (0.000_123_4, "0.000123 Hz"),
            (0.051, "0.051 Hz"),
            (0.07, "0.07 Hz"),
            (0.999_9, "1 Hz"),
            (1.0, "1 Hz"),
            (9.996, "10 Hz"),
            (29.97, "30 Hz"),
            (31.24, "31.2 Hz"),
            (31.25, "31.3 Hz"),
            (99.96, "100 Hz"),
            (100.0, "100 Hz"),
            (999.6, "1000 Hz"),
            (1234.5, "1235 Hz"),
        ] {
            assert_eq!(measured(hz).to_string(), shown, "{hz}");
        }
    }

    fn parse_overrides(written: &str) -> Result<TopicRateOverrides, String> {
        serde_json5::from_str(written).map_err(|error| error.to_string())
    }

    #[test]
    fn a_launcher_states_the_rate_of_a_native_and_of_a_linked_topic() {
        let overrides = parse_overrides(
            r#"[
                { name: "frames", rate_hz: 30 },
                { link_id: "arm", name: "state", rate_hz: 100 },
                { link_id: "gripper", name: "state", rate_hz: 50 },
            ]"#,
        )
        .expect("the rates should parse");
        assert_eq!(overrides.rate_of(None, "frames"), Some(rate(30.0)));
        assert_eq!(overrides.rate_of(Some("arm"), "state"), Some(rate(100.0)));
        assert_eq!(
            overrides.rate_of(Some("gripper"), "state"),
            Some(rate(50.0))
        );
        assert_eq!(overrides.rate_of(None, "state"), None);
        assert_eq!(overrides.rate_of(Some("arm"), "frames"), None);
        assert_eq!(overrides.iter().count(), 3);
        assert!(!overrides.is_empty());
        assert!(TopicRateOverrides::default().is_empty());
    }

    #[test]
    fn two_rates_for_one_topic_are_refused() {
        for (written, topic) in [
            (
                r#"[{ name: "frames", rate_hz: 30 }, { name: "frames", rate_hz: 60 }]"#,
                "`frames`",
            ),
            (
                r#"[{ link_id: "arm", name: "state", rate_hz: 100 },
                    { name: "state", rate_hz: 5 },
                    { link_id: "arm", name: "state", rate_hz: 100 }]"#,
                "`state` (link_id `arm`)",
            ),
        ] {
            let error = parse_overrides(written).expect_err(written);
            assert!(
                error.contains(&format!("the topic {topic} has two rates")),
                "{error}"
            );
        }
    }

    #[test]
    fn a_stated_rate_takes_a_name_a_rate_and_no_other_key() {
        for written in [
            r"[{ rate_hz: 30 }]",
            r#"[{ name: "frames" }]"#,
            r#"[{ name: "frames", rate_hz: 0 }]"#,
            r#"[{ name: "frames", rate_hz: "${parameters:fps}" }]"#,
            r#"[{ name: "frames", rate_hz: 30, qos_profile: "reliable" }]"#,
        ] {
            parse_overrides(written).expect_err(written);
        }
    }

    #[test]
    fn stated_rates_serialize_as_their_list() {
        let overrides = parse_overrides(
            r#"[{ name: "frames", rate_hz: 30 }, { link_id: "arm", name: "state", rate_hz: 100 }]"#,
        )
        .expect("the rates should parse");
        let written = serde_json::to_string(&overrides).unwrap();
        assert_eq!(
            written,
            r#"[{"name":"frames","rate_hz":30.0},{"link_id":"arm","name":"state","rate_hz":100.0}]"#
        );
        assert_eq!(parse_overrides(&written), Ok(overrides));
    }

    #[test]
    fn two_lists_that_state_the_same_rates_in_another_order_are_equal() {
        let stated = parse_overrides(
            r#"[{ name: "frames", rate_hz: 30 }, { link_id: "arm", name: "state", rate_hz: 100 }]"#,
        )
        .expect("the rates should parse");
        let reordered = parse_overrides(
            r#"[{ link_id: "arm", name: "state", rate_hz: 100 }, { name: "frames", rate_hz: 30 }]"#,
        )
        .expect("the rates should parse");
        assert_eq!(stated, reordered);
        assert_eq!(reordered, stated);
    }

    #[test]
    fn two_lists_that_state_another_rate_or_other_topics_differ() {
        let stated = parse_overrides(
            r#"[{ name: "frames", rate_hz: 30 }, { link_id: "arm", name: "state", rate_hz: 100 }]"#,
        )
        .expect("the rates should parse");
        for other in [
            // Another rate for one topic.
            r#"[{ name: "frames", rate_hz: 30 }, { link_id: "arm", name: "state", rate_hz: 50 }]"#,
            // The same name under another `link_id`.
            r#"[{ name: "frames", rate_hz: 30 }, { name: "state", rate_hz: 100 }]"#,
            // One topic less, and one more.
            r#"[{ name: "frames", rate_hz: 30 }]"#,
            r#"[{ name: "frames", rate_hz: 30 }, { link_id: "arm", name: "state", rate_hz: 100 },
                { name: "depth", rate_hz: 15 }]"#,
            "[]",
        ] {
            let other = parse_overrides(other).expect("the rates should parse");
            assert_ne!(stated, other, "{other:?}");
            assert_ne!(other, stated, "{other:?}");
        }
    }
}
