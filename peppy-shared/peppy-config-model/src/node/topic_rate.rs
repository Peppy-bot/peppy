//! The rate a node declares for a topic it emits.
//!
//! A `topics.emits` entry declares its rate as `rate_hz`: a number of hertz,
//! or `${parameters:<name>}`, the parameter of the node that holds the rate.
//! A contract and a pairing document declare the rate of a topic as a number
//! ([`RateHz`]): they have no parameters.

use crate::common::{AnyType, ParameterSchema, ParameterSpec, resolve_parameter_path};
use crate::internal::rate::RateHz;
use crate::{resolve_argument_path, type_token_name};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use std::collections::BTreeMap;
use std::fmt;

use super::TypeToken;

/// The `rate_hz` of a `topics.emits` entry as it is written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TopicRate {
    /// A number of hertz.
    Hz(RateHz),
    /// The parameter of the node that holds the rate, as the dot path of the
    /// parameter in `execution.parameters`.
    Parameter(String),
}

/// What opens a reference to a parameter of the node.
const PARAMETER_REFERENCE_OPEN: &str = "${parameters:";
/// What closes it.
const PARAMETER_REFERENCE_CLOSE: &str = "}";

impl TopicRate {
    /// The rate of an instance that runs with `arguments`: the written
    /// number, or the value of the parameter. `None` when the parameter gives
    /// no rate, because the instance has no value for it or because its value
    /// is not a finite number above zero. A node that takes zero for "as fast
    /// as possible" then declares no rate.
    pub fn resolve(&self, arguments: &BTreeMap<String, AnyType>) -> Option<RateHz> {
        match self {
            Self::Hz(rate) => Some(*rate),
            Self::Parameter(path) => {
                let hz = number_of(resolve_argument_path(arguments, path)?)?;
                RateHz::new(hz).ok()
            }
        }
    }

    /// The rate when it is written as a number; `None` for a reference to a
    /// parameter.
    pub fn written_hz(&self) -> Option<RateHz> {
        match self {
            Self::Hz(rate) => Some(*rate),
            Self::Parameter(_) => None,
        }
    }

    /// Checks that the parameter this rate refers to is a number of
    /// `parameters`. A rate written as a number refers to none.
    pub fn validate_parameter_ref(
        &self,
        parameters: &ParameterSchema,
    ) -> Result<(), InvalidRateParameter> {
        let Self::Parameter(path) = self else {
            return Ok(());
        };
        let refusal = |reason: String| InvalidRateParameter {
            parameter: path.clone(),
            reason,
        };
        match resolve_parameter_path(parameters, path) {
            None => Err(refusal("parameter not found in schema".to_owned())),
            Some(ParameterSpec::Primitive { kind, .. }) if is_number(kind) => Ok(()),
            Some(ParameterSpec::Primitive { kind, .. }) => Err(refusal(format!(
                "parameter must be a number, found \"{}\"",
                type_token_name(kind)
            ))),
            Some(ParameterSpec::Array { .. }) => Err(refusal(
                "parameter must be a number, found an array".to_owned(),
            )),
            Some(ParameterSpec::Group(_)) => Err(refusal(
                "parameter must be a number, found a group".to_owned(),
            )),
        }
    }
}

/// A reference of a `rate_hz` to a parameter that holds no rate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidRateParameter {
    /// The dot path of the parameter, as the reference wrote it.
    pub parameter: String,
    pub reason: String,
}

fn is_number(kind: &TypeToken) -> bool {
    match kind {
        TypeToken::U8
        | TypeToken::U16
        | TypeToken::U32
        | TypeToken::U64
        | TypeToken::I8
        | TypeToken::I16
        | TypeToken::I32
        | TypeToken::I64
        | TypeToken::F32
        | TypeToken::F64 => true,
        TypeToken::Bool | TypeToken::String | TypeToken::Bytes | TypeToken::Time => false,
    }
}

/// The number an argument value holds, when it holds one.
#[expect(
    clippy::cast_precision_loss,
    reason = "a rate in hertz is far below the 2^53 a float holds exactly"
)]
fn number_of(value: &AnyType) -> Option<f64> {
    match value {
        AnyType::Int(value) => Some(*value as f64),
        AnyType::UInt(value) => Some(*value as f64),
        AnyType::Float(value) => Some(*value),
        AnyType::Null
        | AnyType::Bool(_)
        | AnyType::String(_)
        | AnyType::Array(_)
        | AnyType::Object(_) => None,
    }
}

/// The dot path of the parameter that `written` refers to, when `written` is
/// one whole reference: `${parameters:<name>}`, with a name of one or more
/// segments joined by dots.
fn parameter_path(written: &str) -> Option<&str> {
    let path = written
        .strip_prefix(PARAMETER_REFERENCE_OPEN)?
        .strip_suffix(PARAMETER_REFERENCE_CLOSE)?;
    let is_segment = |segment: &str| {
        !segment.is_empty()
            && segment
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    path.split('.').all(is_segment).then_some(path)
}

impl fmt::Display for TopicRate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Hz(rate) => rate.fmt(f),
            Self::Parameter(path) => {
                write!(
                    f,
                    "{PARAMETER_REFERENCE_OPEN}{path}{PARAMETER_REFERENCE_CLOSE}"
                )
            }
        }
    }
}

/// One written form for each value: the number, or the reference as a
/// string.
impl Serialize for TopicRate {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Hz(rate) => rate.serialize(serializer),
            Self::Parameter(_) => serializer.collect_str(self),
        }
    }
}

impl<'de> Deserialize<'de> for TopicRate {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(WrittenTopicRate)
    }
}

/// Reads a rate from a number, or from a string that refers to a parameter.
struct WrittenTopicRate;

impl WrittenTopicRate {
    #[expect(
        clippy::cast_precision_loss,
        reason = "a written whole number of hertz is far below the 2^53 a float holds exactly"
    )]
    fn hz<E: de::Error>(hz: impl Into<i128>) -> Result<TopicRate, E> {
        RateHz::new(hz.into() as f64)
            .map(TopicRate::Hz)
            .map_err(E::custom)
    }
}

impl de::Visitor<'_> for WrittenTopicRate {
    type Value = TopicRate;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(
            "a rate: a finite number of hertz above zero, or the reference \
             `${parameters:<name>}` to the parameter that holds it",
        )
    }

    fn visit_f64<E: de::Error>(self, hz: f64) -> Result<TopicRate, E> {
        RateHz::new(hz).map(TopicRate::Hz).map_err(E::custom)
    }

    fn visit_u64<E: de::Error>(self, hz: u64) -> Result<TopicRate, E> {
        Self::hz(hz)
    }

    fn visit_i64<E: de::Error>(self, hz: i64) -> Result<TopicRate, E> {
        Self::hz(hz)
    }

    fn visit_str<E: de::Error>(self, written: &str) -> Result<TopicRate, E> {
        parameter_path(written)
            .map(|path| TopicRate::Parameter(path.to_owned()))
            .ok_or_else(|| {
                E::custom(format!(
                    "a rate written as a string is the reference `${{parameters:<name>}}` to a \
                     parameter of the node, got \"{written}\""
                ))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(written: &str) -> Result<TopicRate, String> {
        serde_json5::from_str(written).map_err(|error| error.to_string())
    }

    fn hz(hz: f64) -> TopicRate {
        TopicRate::Hz(RateHz::new(hz).expect("a rate above zero"))
    }

    fn parameter(path: &str) -> TopicRate {
        TopicRate::Parameter(path.to_owned())
    }

    fn arguments(json5: &str) -> BTreeMap<String, AnyType> {
        serde_json5::from_str(json5).expect("arguments")
    }

    fn schema(json5: &str) -> ParameterSchema {
        serde_json5::from_str(json5).expect("a parameter schema")
    }

    #[test]
    fn a_number_is_a_rate_in_hertz() {
        assert_eq!(parse("100"), Ok(hz(100.0)));
        assert_eq!(parse("29.97"), Ok(hz(29.97)));
    }

    #[test]
    fn a_reference_names_the_parameter_that_holds_the_rate() {
        assert_eq!(
            parse("\"${parameters:state_rate_hz}\""),
            Ok(parameter("state_rate_hz"))
        );
        assert_eq!(
            parse("\"${parameters:video.fps}\""),
            Ok(parameter("video.fps"))
        );
    }

    #[test]
    fn a_number_that_is_no_rate_is_refused() {
        for written in ["0", "-30", "Infinity", "NaN"] {
            let error = parse(written).expect_err(written);
            assert!(
                error.contains("a rate is a finite number of hertz above zero"),
                "{written}: {error}"
            );
        }
    }

    #[test]
    fn a_string_that_is_not_one_whole_reference_is_refused() {
        for written in [
            "\"100\"",
            "\"fps\"",
            "\"${parameters:}\"",
            "\"${parameters:fps\"",
            "\"${parameters:fps} \"",
            "\"${parameters:video..fps}\"",
            "\"${parameters:fps}${parameters:fps}\"",
            "\"${arguments:fps}\"",
        ] {
            let error = parse(written).expect_err(written);
            assert!(
                error.contains("a rate written as a string is the reference"),
                "{written}: {error}"
            );
        }
    }

    #[test]
    fn a_value_that_is_neither_a_number_nor_a_string_is_refused() {
        for written in ["true", "null", "[100]", "{hz: 100}"] {
            let error = parse(written).expect_err(written);
            assert!(error.contains("a rate"), "{written}: {error}");
        }
    }

    #[test]
    fn each_rate_serializes_to_the_form_it_is_written_in() {
        assert_eq!(serde_json::to_string(&hz(100.0)).unwrap(), "100.0");
        assert_eq!(
            serde_json::to_string(&parameter("video.fps")).unwrap(),
            "\"${parameters:video.fps}\""
        );
        for rate in [hz(29.97), parameter("fps")] {
            let written = serde_json::to_string(&rate).unwrap();
            assert_eq!(serde_json::from_str::<TopicRate>(&written).unwrap(), rate);
        }
        assert_eq!(hz(100.0).to_string(), "100 Hz");
        assert_eq!(parameter("fps").to_string(), "${parameters:fps}");
    }

    #[test]
    fn a_written_number_resolves_to_itself_whatever_the_arguments() {
        assert_eq!(hz(30.0).resolve(&BTreeMap::new()), RateHz::new(30.0).ok());
        assert_eq!(hz(30.0).written_hz(), RateHz::new(30.0).ok());
        assert_eq!(parameter("fps").written_hz(), None);
    }

    #[test]
    fn a_reference_resolves_to_the_value_of_its_parameter() {
        let arguments = arguments("{state_rate_hz: 100, video: {fps: 29.97}, gain: -3}");
        assert_eq!(
            parameter("state_rate_hz").resolve(&arguments),
            RateHz::new(100.0).ok()
        );
        assert_eq!(
            parameter("video.fps").resolve(&arguments),
            RateHz::new(29.97).ok()
        );
    }

    #[test]
    fn a_parameter_with_no_rate_to_give_resolves_to_none() {
        let arguments = arguments("{fps: 0, gain: -3, name: \"left\", video: {fps: 30}}");
        for path in ["fps", "gain", "name", "video", "missing", "video.missing"] {
            assert_eq!(parameter(path).resolve(&arguments), None, "{path}");
        }
    }

    #[test]
    fn a_reference_to_a_number_of_the_schema_is_valid() {
        let parameters = schema("{state_rate_hz: \"u32\", video: {fps: \"f64\"}, gain: \"i8\"}");
        for path in ["state_rate_hz", "video.fps", "gain"] {
            assert_eq!(
                parameter(path).validate_parameter_ref(&parameters),
                Ok(()),
                "{path}"
            );
        }
        assert_eq!(
            hz(30.0).validate_parameter_ref(&ParameterSchema::new()),
            Ok(())
        );
    }

    #[test]
    fn a_reference_to_what_is_no_number_of_the_schema_is_refused() {
        let parameters = schema(
            "{name: \"string\", on: \"bool\", video: {fps: \"f64\"}, gains: {$type: \"array\", $items: \"f32\"}}",
        );
        for (path, reason) in [
            ("missing", "parameter not found in schema"),
            ("video.missing", "parameter not found in schema"),
            ("name", "parameter must be a number, found \"string\""),
            ("on", "parameter must be a number, found \"bool\""),
            ("video", "parameter must be a number, found a group"),
            ("gains", "parameter must be a number, found an array"),
        ] {
            assert_eq!(
                parameter(path).validate_parameter_ref(&parameters),
                Err(InvalidRateParameter {
                    parameter: path.to_owned(),
                    reason: reason.to_owned(),
                }),
                "{path}"
            );
        }
    }
}
