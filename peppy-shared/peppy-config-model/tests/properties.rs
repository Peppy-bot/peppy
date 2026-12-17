//! Properties of the parsers and validators of the configuration documents,
//! on drawn inputs:
//!
//! - A JSON5 integer field reads a literal exactly when it fits. Floating-point
//!   literals belong to floating-point fields, including infinities and NaN.
//! - A string survives its JSON5 text, including raw line and paragraph separators.
//! - A text over the characters a name allows is a name and a repository node
//!   name (`validate_repo_node_name`), a repository node tag
//!   (`validate_repo_node_tag`) when it starts with a letter, and a core node
//!   name and a copy name when it is at most 63 characters and not `self`; each
//!   prints back as it is written, and each refuses the empty text.
//! - A name with one character outside that set is refused by each of them.
//! - A text that holds no character a wire segment refuses, `@` aside, is a
//!   namespace that prints back as it is written, unless it is empty; with a
//!   printable ASCII character added anywhere, honez keeps it a namespace
//!   exactly when the wire segment rule, `@` aside, does not refuse that
//!   character.
//! - Words of lowercase letters and digits that each start with a letter,
//!   joined by one `_`, are a failure kind name and a mark name when they fit
//!   in 64 bytes.
//! - A word name with a character outside that set, an empty word, a word
//!   that starts with a digit, or more than 64 bytes is refused by both.
//! - The whole milliseconds and nanoseconds of a duration are its count when
//!   the count fits in a `u64`, and `u64::MAX` when it does not.
//! - A number is a rate exactly when it is from `RateHz::MIN_HZ` to
//!   `RateHz::MAX_HZ`; its JSON5 text (whole, a float, `NaN` or an infinity)
//!   reads as that rate, declared or emitted, or is refused with its refusal.
//! - The rate of a `topics.emits` entry survives its text, as a number and as
//!   a reference to a parameter, and a reference with an empty segment or a
//!   `}` in its path, or without its opening or its closing, is refused.
//! - The size estimate of a message format is whole words, flags a variable
//!   field exactly when the format holds one, and never shrinks when a field
//!   is added.
//! - An array of `8k` items costs `k` times an array of 8 of them, beyond the
//!   array of none, and 8 scalars cost 8 times the size of their Rust type.
//! - A pairing `link_id` that holds an ASCII letter or digit is kept trimmed,
//!   and is refused exactly when it holds a character that a wire segment
//!   refuses; one with no ASCII letter or digit, such as the sentinels `*`,
//!   `**` and `_`, is refused by its field.
//! - The name of a `topics.emits`, `services.exposes` or `actions.exposes`
//!   entry with no ASCII letter or digit is refused as empty when it is
//!   blank, and by name otherwise.
//! - The `link_id` of a clock domain is a wire segment that gives back the
//!   name and the 16 hexadecimal digits of the incarnation of the domain.
//! - `NodeConfigParser::from_content` returns on any text, arbitrary or an
//!   edited example configuration.
//! - A message format breaks a format rule exactly where it holds a field
//!   named like transport metadata or a fixed-length array of items that are
//!   not scalars, and the refusal names the path of that field.
//! - A message format that writes a field name twice, at any depth, is
//!   refused with the path to the object that writes it.
//! - A format field name parses exactly when its first ASCII letter or digit
//!   is a letter; another is refused with its name and one to write.
//! - Parsing a node configuration keeps the written order of the fields of a
//!   message format at every depth.
//! - The fingerprint of a configuration is the SHA-256 of its bytes: one
//!   fingerprint for one text, which verifies the file it was made from and
//!   refuses the same configuration with its format fields in another order.

mod support;

use std::assert_matches;
use std::fs;
use std::time::Duration;

use config_test_support::{
    FieldNames, MAX_LENGTH, MAX_NESTING, TYPE_TOKENS, field_maps, fields, formats, parsed_format,
};
use hegel::TestCase;
use hegel::generators::{self as gs, PrintableGenerator};
use indexmap::IndexMap;
use peppy_config_model::consts::{
    ALLOWED_CONFIG_CHARS, NODE_CONFIG_FILE, PEPPYGEN_OUTPUT_PATH, WIRE_SEGMENT_RESERVED_CHARS,
    wire_segment_reserved_char,
};
use peppy_config_model::duration::{saturating_millis, saturating_nanos};
use peppy_config_model::failure_kind::FailureKindName;
use peppy_config_model::fingerprint::{
    ManifestFingerprint, fingerprint_for_bytes, generate_node_config_fingerprint,
    read_codegen_fingerprint, verify_codegen_fingerprint,
};
use peppy_config_model::mark::{MarkName, Marks};
use peppy_config_model::namespace::{LOCAL_NAMESPACE, Namespace};
use peppy_config_model::node::{
    ArrayKind, ArraySchema, EmittedTopic, FormatRuleViolation, Interfaces, MessageFormat,
    NodeConfigParser, ObjectKind, ObjectSchema, PrimitiveSchema, SchemaType, TopicRate, TypeToken,
    estimate_serialized_size,
};
use peppy_config_model::rate::RateHz;
use peppy_config_model::repo_node_id::{validate_repo_node_name, validate_repo_node_tag};
use peppy_config_model::runtime::{
    ClockDomainId, ClockIncarnation, CopyName, CopyNameError, CoreNodeName, CoreNodeNameError,
    CoreNodeTarget, MAX_CORE_NODE_NAME_LEN, Name, RuntimeConfig, SELF_CORE_NODE,
};
use peppy_config_model::{ConfigError, ParsingError, type_token_name};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use support::{examples_root, find_node_configs};

/// `value` written as JSON5 and read back.
fn survives_its_text<T: Serialize + DeserializeOwned>(value: &T) -> T {
    let text = json5::to_string(value).expect("the value is written");
    json5::from_str(&text).unwrap_or_else(|error| panic!("{error}\n{text}"))
}

/// `text` as a JSON string literal, which JSON5 reads as well.
fn json_string(text: &str) -> String {
    serde_json::to_string(text).expect("a string is written")
}

/// `text` with `inserted` at a drawn character position.
fn with_inserted(tc: &TestCase, text: &str, inserted: char) -> String {
    let mut chars: Vec<char> = text.chars().collect();
    let at = tc.draw(gs::integers::<usize>().max_value(chars.len()));
    chars.insert(at, inserted);
    chars.into_iter().collect()
}

/// The longest drawn namespace or `link_id` text.
const MAX_DRAWN_TEXT: usize = 12;

/// Texts of `min_size` to `max_size` characters with none of `excluded`:
/// printable ASCII, where the characters that the wire rules name sit, or
/// any Unicode text.
#[hegel::composite]
fn texts_without(tc: &TestCase, excluded: String, min_size: usize, max_size: usize) -> String {
    let text = if tc.draw(gs::booleans()) {
        gs::text()
            .min_codepoint(u32::from(' '))
            .max_codepoint(u32::from('~'))
    } else {
        gs::text()
    };
    tc.draw(
        text.exclude_characters(&excluded)
            .min_size(min_size)
            .max_size(max_size),
    )
}

/// One character of `set`.
fn characters_of(set: &str) -> impl PrintableGenerator<char> {
    gs::sampled_from(set.chars().collect::<Vec<_>>())
}

/// The lowercase ASCII letters.
const LOWERCASE_LETTERS: &str = "abcdefghijklmnopqrstuvwxyz";
/// The uppercase ASCII letters.
const UPPERCASE_LETTERS: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ";
/// The ASCII digits.
const DIGITS: &str = "0123456789";

/// The characters of a word of a word name: lowercase ASCII letters and
/// digits.
fn word_characters() -> String {
    [LOWERCASE_LETTERS, DIGITS].concat()
}

/// The ASCII letters and digits, one of which a pairing slot `link_id` and
/// the name of a produced entry hold.
fn ascii_alphanumerics() -> String {
    [LOWERCASE_LETTERS, UPPERCASE_LETTERS, DIGITS].concat()
}

/// The ASCII letters, one of which comes first among the ASCII letters and
/// digits of a format field name.
fn ascii_letters() -> String {
    [LOWERCASE_LETTERS, UPPERCASE_LETTERS].concat()
}

/// How often a property draws the one reserved value of its domain (`self`,
/// `local`) in place of a drawn text.
const RESERVED_VALUE_CHANCE: f64 = 0.1;

// -- JSON5 --

fn json5_field<T: DeserializeOwned>(literal: &str) -> Result<T, json5::Error> {
    #[derive(serde::Deserialize)]
    struct Field<T> {
        value: T,
    }

    Ok(json5::from_str::<Field<T>>(&format!("{{value: {literal}}}"))?.value)
}

#[hegel::test]
fn json5_integer_fields_read_exactly_the_values_that_fit(tc: TestCase) {
    let value = tc.draw(gs::integers::<u64>());
    for literal in [value.to_string(), format!("0x{value:x}")] {
        assert_eq!(json5_field::<u64>(&literal).unwrap(), value);
        assert_eq!(json5_field::<u8>(&literal).ok(), u8::try_from(value).ok());
        assert_eq!(json5_field::<i64>(&literal).ok(), i64::try_from(value).ok());
    }

    let signed = tc.draw(gs::integers::<i128>());
    let literal = signed.to_string();
    assert_eq!(json5_field::<i128>(&literal).unwrap(), signed);
    assert_eq!(
        json5_field::<u64>(&literal).ok(),
        u64::try_from(signed).ok()
    );
}

#[test]
fn json5_integer_fields_refuse_rounding_and_overflow() {
    for literal in [
        "1.5",
        "80.9",
        "42.0",
        "1e30",
        "Infinity",
        "-Infinity",
        "NaN",
        "-1",
        "18446744073709551616",
    ] {
        json5_field::<u64>(literal).unwrap_err();
    }
    json5_field::<u16>("70000").unwrap_err();
    json5_field::<u8>("0x100").unwrap_err();
    for value in [(1 << 53) + 1, u64::MAX] {
        assert_eq!(json5_field::<u64>(&value.to_string()).unwrap(), value);
    }
}

#[test]
fn json5_float_fields_keep_non_finite_values() {
    assert_eq!(
        json5_field::<f64>("Infinity").unwrap().to_bits(),
        f64::INFINITY.to_bits()
    );
    assert_eq!(
        json5_field::<f64>("-Infinity").unwrap().to_bits(),
        f64::NEG_INFINITY.to_bits()
    );
    assert!(json5_field::<f64>("NaN").unwrap().is_nan());
}

#[hegel::test]
fn json5_strings_survive_their_text_with_raw_or_escaped_separators(tc: TestCase) {
    let text = tc.draw(gs::text());
    assert_eq!(survives_its_text(&text), text);
    let separated = format!("\u{2028}{text}\u{2029}");
    assert_eq!(survives_its_text(&separated), separated);
    assert_eq!(
        json5::from_str::<String>(&json_string(&separated)).unwrap(),
        separated
    );
}

// -- identifiers --

/// How far from a length bound a drawn length near that bound falls.
const NEAR_BOUND: usize = 2;

/// A length of zero up to `bound`, or within [`NEAR_BOUND`] of `bound`.
#[hegel::composite]
fn lengths_up_to_or_near(tc: &TestCase, bound: usize) -> usize {
    if tc.draw(gs::booleans()) {
        return tc.draw(gs::integers::<usize>().max_value(bound));
    }
    tc.draw(
        gs::integers::<usize>()
            .min_value(bound - NEAR_BOUND)
            .max_value(bound + NEAR_BOUND),
    )
}

/// Texts over the characters a name allows, of a length up to or near the
/// longest core node name.
#[hegel::composite]
fn allowed_texts(tc: &TestCase) -> String {
    let length = tc.draw(lengths_up_to_or_near(MAX_CORE_NODE_NAME_LEN));
    tc.draw(
        gs::text()
            .alphabet(ALLOWED_CONFIG_CHARS)
            .min_size(length)
            .max_size(length),
    )
}

#[hegel::test]
fn a_text_over_the_allowed_characters_is_a_name_and_prints_back(tc: TestCase) {
    let text = if tc.draw(gs::weighted_booleans(RESERVED_VALUE_CHANCE)) {
        SELF_CORE_NODE.to_owned()
    } else {
        tc.draw(allowed_texts())
    };
    if text.is_empty() {
        assert_matches!(Name::new(""), Err(ParsingError::EmptyName));
        validate_repo_node_name("", "name").unwrap_err();
        assert_eq!(
            validate_repo_node_tag("", "tag"),
            Err("empty tag".to_owned())
        );
        assert_eq!(CoreNodeName::new(""), Err(CoreNodeNameError::Malformed));
        let malformed = CopyNameError::Malformed(CoreNodeNameError::Malformed);
        assert_eq!(CopyName::new(""), Err(malformed));
        assert_eq!(CoreNodeTarget::parse(""), Err(CoreNodeNameError::Malformed));
        return;
    }
    let name = Name::new(text.as_str()).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(name.to_string(), text);
    assert_eq!(survives_its_text(&name), name);
    validate_repo_node_name(&text, "name").unwrap();
    match validate_repo_node_tag(&text, "tag") {
        Ok(()) => assert!(text.starts_with(|c: char| c.is_ascii_alphabetic())),
        Err(error) => assert!(
            !text.starts_with(|c: char| c.is_ascii_alphabetic()),
            "{error}"
        ),
    }

    let machine = CoreNodeName::new(text.as_str());
    let copy = CopyName::new(text.as_str());
    let target = CoreNodeTarget::parse(&text);
    if text == SELF_CORE_NODE {
        assert_eq!(machine, Err(CoreNodeNameError::Reserved));
        assert_eq!(copy, Err(CopyNameError::Reserved));
        assert_eq!(target, Ok(CoreNodeTarget::Coordinator));
    } else if text.len() > MAX_CORE_NODE_NAME_LEN {
        assert_eq!(machine, Err(CoreNodeNameError::Malformed));
        let malformed = CopyNameError::Malformed(CoreNodeNameError::Malformed);
        assert_eq!(copy, Err(malformed));
        assert_eq!(target, Err(CoreNodeNameError::Malformed));
    } else {
        let machine = machine.unwrap();
        assert_eq!(machine.as_str(), text);
        assert_eq!(survives_its_text(&machine), machine);
        let copy = copy.unwrap();
        assert_eq!(copy.as_name(), &name);
        assert_eq!(survives_its_text(&copy), copy);
        assert_eq!(target, Ok(CoreNodeTarget::Named(machine)));
    }
}

#[hegel::test]
fn a_name_with_a_character_outside_the_allowed_set_is_refused(tc: TestCase) {
    let allowed = tc.draw(
        gs::text()
            .alphabet(ALLOWED_CONFIG_CHARS)
            .max_size(MAX_CORE_NODE_NAME_LEN),
    );
    let outside = tc.draw(gs::characters().exclude_characters(ALLOWED_CONFIG_CHARS));
    let text = with_inserted(&tc, &allowed, outside);
    assert_matches!(
        Name::new(text.as_str()),
        Err(ParsingError::InvalidName(refused, set)) if refused == text && set == ALLOWED_CONFIG_CHARS
    );
    json5::from_str::<Name>(&json_string(&text)).unwrap_err();
    validate_repo_node_name(&text, "name").unwrap_err();
    validate_repo_node_tag(&text, "tag").unwrap_err();
    assert_eq!(
        CoreNodeName::new(text.as_str()),
        Err(CoreNodeNameError::Malformed)
    );
    assert_eq!(
        CopyName::new(text.as_str()),
        Err(CopyNameError::Malformed(CoreNodeNameError::Malformed))
    );
}

// -- namespaces --

/// The characters that a key expression chunk with no wildcard refuses: those
/// that a wire segment refuses, but `@`, which honez accepts and which only
/// `peppy node run --link KEY@TARGET` and `peppy stack launch --place
/// NAME@CORE_NODE` split on. A namespace is held to the rule of honez itself,
/// so the namespace property ties the wire segment rule to it.
fn key_expression_reserved_chars() -> String {
    WIRE_SEGMENT_RESERVED_CHARS
        .chars()
        .filter(|c| *c != '@')
        .collect()
}

#[hegel::test]
fn a_namespace_is_one_key_expression_chunk_with_no_wildcard(tc: TestCase) {
    let text = if tc.draw(gs::weighted_booleans(RESERVED_VALUE_CHANCE)) {
        LOCAL_NAMESPACE.to_owned()
    } else {
        tc.draw(texts_without(
            key_expression_reserved_chars(),
            0,
            MAX_DRAWN_TEXT,
        ))
    };
    match Namespace::parse(&text) {
        Ok(namespace) => {
            assert_eq!(namespace.to_string(), text);
            assert_eq!(namespace.is_local(), text == LOCAL_NAMESPACE);
            assert_eq!(survives_its_text(&namespace), namespace);
        }
        Err(refusal) => {
            assert!(text.is_empty(), "{refusal}");
            assert_eq!(refusal.value(), "");
        }
    }

    let reserved = key_expression_reserved_chars();
    for character in ' '..='~' {
        let holding = with_inserted(&tc, &text, character);
        match Namespace::parse(&holding) {
            Ok(_) => assert!(!reserved.contains(character), "{holding:?}"),
            Err(refusal) => {
                assert!(reserved.contains(character), "{refusal}");
                assert_eq!(refusal.value(), holding);
                json5::from_str::<Namespace>(&json_string(&holding)).unwrap_err();
            }
        }
    }
}

// -- word names --

/// A word of a word name: a lowercase ASCII letter, then lowercase ASCII
/// letters and digits.
#[hegel::composite]
fn words(tc: &TestCase) -> String {
    let initial = tc.draw(characters_of(LOWERCASE_LETTERS));
    let rest = tc.draw(gs::text().alphabet(&word_characters()).max_size(12));
    format!("{initial}{rest}")
}

/// The two parsers of word names agree on `text`: both accept it, or both
/// refuse it for one reason.
fn word_name(text: &str) -> Result<String, &'static str> {
    match (FailureKindName::parse(text), MarkName::parse(text)) {
        (Ok(kind), Ok(mark)) => {
            assert_eq!(kind.as_str(), mark.as_str());
            assert_eq!(survives_its_text(&kind), kind);
            assert_eq!(survives_its_text(&mark), mark);
            Ok(kind.as_str().to_owned())
        }
        (Err(kind), Err(mark)) => {
            assert_eq!((kind.name.as_str(), kind.reason), (text, mark.reason));
            assert_eq!(mark.name, text);
            Err(kind.reason)
        }
        disagreement => panic!("the parsers disagree on {text:?}: {disagreement:?}"),
    }
}

/// `parts` joined by `_`, with the last part grown by drawn word characters
/// to make the name `length` bytes, when it is shorter.
fn joined_to_length(tc: &TestCase, mut parts: Vec<String>, length: usize) -> String {
    let short_by = length.saturating_sub(parts.join("_").len());
    let tail = tc.draw(
        gs::text()
            .alphabet(&word_characters())
            .min_size(short_by)
            .max_size(short_by),
    );
    parts
        .last_mut()
        .expect("a word name has a word")
        .push_str(&tail);
    parts.join("_")
}

#[hegel::test]
fn words_joined_by_one_underscore_are_a_word_name_when_they_fit(tc: TestCase) {
    assert_eq!(FailureKindName::MAX_LEN, MarkName::MAX_LEN);
    let parts = tc.draw(gs::vecs(words()).min_size(1).max_size(3));
    let length = tc.draw(lengths_up_to_or_near(FailureKindName::MAX_LEN));
    let text = joined_to_length(&tc, parts, length);
    match word_name(&text) {
        Ok(name) => assert_eq!(name, text),
        Err(reason) => assert!(text.len() > FailureKindName::MAX_LEN, "{reason}"),
    }
}

#[hegel::test]
fn a_word_name_that_breaks_the_rule_is_refused(tc: TestCase) {
    let mut parts: Vec<String> = tc.draw(gs::vecs(words()).min_size(1).max_size(3));
    let broken = match tc.draw(gs::integers::<u8>().max_value(3)) {
        0 => {
            let outside =
                tc.draw(gs::characters().exclude_characters(&format!("{}_", word_characters())));
            with_inserted(&tc, &parts.join("_"), outside)
        }
        1 => {
            let at = tc.draw(gs::integers::<usize>().max_value(parts.len()));
            parts.insert(at, String::new());
            parts.join("_")
        }
        2 => {
            let digit = tc.draw(characters_of(DIGITS));
            let at = tc.draw(gs::integers::<usize>().max_value(parts.len() - 1));
            parts[at].insert(0, digit);
            parts.join("_")
        }
        _ => {
            let length = tc.draw(
                gs::integers::<usize>()
                    .min_value(FailureKindName::MAX_LEN + 1)
                    .max_value(FailureKindName::MAX_LEN + NEAR_BOUND),
            );
            joined_to_length(&tc, parts, length)
        }
    };
    word_name(&broken).unwrap_err();
}

// -- duration --

/// The nanoseconds of a second, the bound of the nanoseconds of a `Duration`.
const NANOS_PER_SECOND: u32 = 1_000_000_000;

#[hegel::test]
fn the_whole_count_of_a_duration_is_kept_when_it_fits_and_stops_at_the_largest(tc: TestCase) {
    let duration = Duration::new(
        tc.draw(gs::integers::<u64>()),
        tc.draw(gs::integers::<u32>().max_value(NANOS_PER_SECOND - 1)),
    );
    let largest = u128::from(u64::MAX);
    assert_eq!(
        u128::from(saturating_millis(duration)),
        duration.as_millis().min(largest)
    );
    assert_eq!(
        u128::from(saturating_nanos(duration)),
        duration.as_nanos().min(largest)
    );
}

// -- rate --

/// Numbers of hertz from the lowest rate to the highest.
fn rates_in_range() -> impl PrintableGenerator<f64> {
    gs::floats::<f64>()
        .min_value(RateHz::MIN_HZ)
        .max_value(RateHz::MAX_HZ)
}

/// `hz` as JSON5 text that reads as a float: in exponent form when it is
/// finite, and as the literal `NaN`, `Infinity` or `-Infinity` when it is
/// not.
fn float_text(hz: f64) -> String {
    if hz.is_finite() {
        return format!("{hz:e}");
    }
    json5::to_string(&hz).expect("a number is written")
}

/// `text` reads as the rate of `hz` hertz, as a declared rate and as the
/// `rate_hz` of a `topics.emits` entry, when `hz` is a rate, and is refused
/// with the refusal of `hz` when it is not.
fn assert_reads_as_rate_of(text: &str, hz: f64) {
    let expected = RateHz::new(hz);
    let declared = json5::from_str::<RateHz>(text);
    let emitted = json5::from_str::<TopicRate>(text)
        .map(|rate| rate.written_hz().expect("a number is not a reference"));
    for read in [declared, emitted] {
        match (&read, &expected) {
            (Ok(read), Ok(rate)) => assert_eq!(read, rate, "{text}"),
            (Err(error), Err(refusal)) => assert!(
                error.to_string().contains(&refusal.to_string()),
                "{text}: {error}"
            ),
            _ => panic!("{text}: read {read:?}, expected {expected:?}"),
        }
    }
}

/// The float nearest to `whole`: the rate that a whole number reads as. It is
/// `whole` itself up to 2^53, and rounded above.
#[expect(
    clippy::cast_precision_loss,
    reason = "a whole number above 2^53 rounds to the nearest float, as the rate parser rounds it"
)]
fn nearest_float(whole: i64) -> f64 {
    whole as f64
}

#[hegel::test]
fn a_number_is_a_rate_exactly_when_it_is_in_range_and_reads_so_from_its_text(tc: TestCase) {
    let hz = if tc.draw(gs::booleans()) {
        tc.draw(rates_in_range())
    } else {
        tc.draw(gs::floats::<f64>())
    };
    let in_range = (RateHz::MIN_HZ..=RateHz::MAX_HZ).contains(&hz);
    match RateHz::new(hz) {
        Ok(rate) => {
            assert!(in_range, "{hz}");
            assert_eq!(rate.get().to_bits(), hz.to_bits());
            assert_eq!(survives_its_text(&rate), rate);
            assert!(rate.period() > Duration::ZERO, "{hz}");
        }
        Err(error) => assert!(!in_range, "{hz}: {error}"),
    }
    assert_reads_as_rate_of(&float_text(hz), hz);

    let whole = tc.draw(gs::integers::<i64>());
    assert_reads_as_rate_of(&whole.to_string(), nearest_float(whole));
}

// -- topic rate --

/// What opens and closes a reference of a `rate_hz` to a parameter of the
/// node: `${parameters:<name>}`.
const REFERENCE_OPEN: &str = "${parameters:";
const REFERENCE_CLOSE: char = '}';

/// One segment of the dot path of a parameter: any text but a dot or the
/// closing brace.
fn path_segments() -> impl PrintableGenerator<String> {
    gs::text()
        .exclude_characters(&format!(".{REFERENCE_CLOSE}"))
        .min_size(1)
        .max_size(6)
}

#[hegel::test]
fn a_topic_rate_survives_its_text_and_a_broken_reference_is_refused(tc: TestCase) {
    let number = TopicRate::Hz(RateHz::new(tc.draw(rates_in_range())).unwrap());
    assert_eq!(survives_its_text(&number), number);

    let mut segments = tc.draw(gs::vecs(path_segments()).min_size(1).max_size(3));
    let path = segments.join(".");
    let reference = TopicRate::Parameter(path.clone());
    assert_eq!(
        reference.to_string(),
        format!("{REFERENCE_OPEN}{path}{REFERENCE_CLOSE}")
    );
    assert_eq!(survives_its_text(&reference), reference);

    let broken = match tc.draw(gs::integers::<u8>().max_value(3)) {
        0 => {
            let path = with_inserted(&tc, &path, REFERENCE_CLOSE);
            format!("{REFERENCE_OPEN}{path}{REFERENCE_CLOSE}")
        }
        1 => {
            let at = tc.draw(gs::integers::<usize>().max_value(segments.len()));
            segments.insert(at, String::new());
            format!("{REFERENCE_OPEN}{}{REFERENCE_CLOSE}", segments.join("."))
        }
        2 => format!("{path}{REFERENCE_CLOSE}"),
        _ => format!("{REFERENCE_OPEN}{path}"),
    };
    json5::from_str::<TopicRate>(&json_string(&broken)).unwrap_err();
}

// -- message formats --

/// The most fields of one drawn object.
const MAX_FIELDS: usize = 3;

fn type_tokens() -> impl PrintableGenerator<TypeToken> {
    gs::sampled_from(TYPE_TOKENS.to_vec())
}

/// The type tokens that `keep` keeps.
fn tokens_where(keep: impl Fn(&TypeToken) -> bool) -> impl PrintableGenerator<TypeToken> {
    gs::sampled_from(TYPE_TOKENS.into_iter().filter(keep).collect::<Vec<_>>())
}

/// Field names: a letter, then letters and `_`; short, so that two fields of
/// one object draw the same name.
#[hegel::composite]
fn field_names(tc: &TestCase) -> String {
    let first = tc.draw(characters_of("ab"));
    let rest = tc.draw(gs::text().alphabet("ab_").max_size(2));
    format!("{first}{rest}")
}

/// An object of `fields`.
fn object(fields: IndexMap<String, SchemaType>) -> SchemaType {
    SchemaType::Object(ObjectSchema {
        kind: ObjectKind::Object,
        fields,
        optional: false,
        marks: Marks::none(),
        description: None,
    })
}

/// An array of `length` `items`.
fn fixed_length_array(items: SchemaType, length: usize) -> SchemaType {
    SchemaType::Array(ArraySchema {
        kind: ArrayKind::Array,
        items: Box::new(items),
        length: Some(length),
        optional: false,
        marks: Marks::none(),
        description: None,
    })
}

/// The names that [`field_names`] draws, distinct within an object.
#[derive(Debug, Clone, Copy)]
struct ShortNames;

impl FieldNames for ShortNames {
    fn draw(self, tc: &TestCase, min_fields: usize) -> Vec<String> {
        tc.draw(
            gs::vecs(field_names())
                .unique(true)
                .min_size(min_fields)
                .max_size(MAX_FIELDS),
        )
    }
}

/// A drawn format: its JSON as a contract writes it, and the format that the
/// parser reads from it.
struct Drawn {
    written: Value,
    value: MessageFormat,
}

/// A format of one or more fields.
fn draw_format(tc: &TestCase) -> Drawn {
    let written = tc.draw(formats(ShortNames, 1));
    Drawn {
        value: parsed_format(&written),
        written,
    }
}

/// The fields of an object `nesting` deep below the root of a format: at
/// least `min_fields` of them.
fn draw_fields(tc: &TestCase, nesting: usize, min_fields: usize) -> IndexMap<String, SchemaType> {
    let written = tc.draw(field_maps(ShortNames, nesting, min_fields));
    parsed_format(&Value::Object(written)).0
}

/// The path of each field of `written`, the JSON of a format, in the order
/// of [`field_paths`]: the names of the fields it is nested in, then its own
/// name.
fn written_field_paths(written: &Value) -> Vec<Vec<String>> {
    let nested_paths = |field: &Value| match field.get("$type").and_then(Value::as_str) {
        Some("array") => written_field_paths(&field["$items"]),
        _ => written_field_paths(field),
    };
    written
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(name, _)| !name.starts_with('$'))
        .flat_map(|(name, field)| {
            std::iter::once(vec![name.clone()]).chain(
                nested_paths(field)
                    .into_iter()
                    .map(|path| [vec![name.clone()], path].concat()),
            )
        })
        .collect()
}

/// The fields nested in a field: those of an object, or of the objects an
/// array holds.
fn nested_fields(schema: &SchemaType) -> Option<&IndexMap<String, SchemaType>> {
    match schema {
        SchemaType::Object(object) => Some(&object.fields),
        SchemaType::Array(array) => nested_fields(&array.items),
        SchemaType::Type(_) | SchemaType::Primitive(_) => None,
    }
}

fn nested_fields_mut(schema: &mut SchemaType) -> Option<&mut IndexMap<String, SchemaType>> {
    match schema {
        SchemaType::Object(object) => Some(&mut object.fields),
        SchemaType::Array(array) => nested_fields_mut(&mut array.items),
        SchemaType::Type(_) | SchemaType::Primitive(_) => None,
    }
}

/// The path of each field of `fields`, depth first: the names of the fields
/// it is nested in, then its own name.
fn field_paths(fields: &IndexMap<String, SchemaType>) -> Vec<Vec<String>> {
    fields
        .iter()
        .flat_map(|(name, schema)| {
            let nested = nested_fields(schema).map_or_default(field_paths);
            std::iter::once(vec![name.clone()]).chain(
                nested
                    .into_iter()
                    .map(|path| [vec![name.clone()], path].concat()),
            )
        })
        .collect()
}

/// The fields that hold the field at `path`: those of the format, or of the
/// object that the path passes through last.
fn siblings_mut<'a>(
    fields: &'a mut IndexMap<String, SchemaType>,
    path: &[String],
) -> &'a mut IndexMap<String, SchemaType> {
    let (_, parents) = path.split_last().expect("a path names a field");
    if parents.is_empty() {
        return fields;
    }
    nested_fields_mut(field_mut(fields, parents)).expect("the path passes through an object")
}

/// Renames the field at `path` to `name`, in its place.
fn rename_field(fields: &mut IndexMap<String, SchemaType>, path: &[String], name: &str) {
    let siblings = siblings_mut(fields, path);
    let at = siblings
        .get_index_of(path.last().expect("a path names a field"))
        .expect("the path names a field");
    let (_, field) = siblings.shift_remove_index(at).expect("a field");
    siblings.shift_insert(at, name.to_owned(), field);
}

/// The field at `path` in `fields`.
fn field_mut<'a>(
    fields: &'a mut IndexMap<String, SchemaType>,
    path: &[String],
) -> &'a mut SchemaType {
    let (name, rest) = path.split_first().expect("a path names a field");
    let field = fields.get_mut(name).expect("the path names a field");
    if rest.is_empty() {
        return field;
    }
    field_mut(
        nested_fields_mut(field).expect("the path passes through an object"),
        rest,
    )
}

/// Bytes in a word of the Cap'n Proto layout that the size estimate follows.
const WORD_BYTES: usize = 8;

/// Whether `schema` holds a value whose size it leaves open: a string,
/// bytes, or an array with no `$length`.
fn is_open_size(schema: &SchemaType) -> bool {
    match schema {
        SchemaType::Type(token) | SchemaType::Primitive(PrimitiveSchema { kind: token, .. }) => {
            matches!(token, TypeToken::String | TypeToken::Bytes)
        }
        SchemaType::Array(array) => array.length.is_none() || is_open_size(&array.items),
        SchemaType::Object(object) => object.fields.values().any(is_open_size),
    }
}

#[hegel::test]
fn the_size_estimate_is_whole_words_flags_variable_fields_and_never_shrinks(tc: TestCase) {
    let drawn = draw_format(&tc);
    let framing = estimate_serialized_size(&MessageFormat::default());
    assert!(!framing.has_variable);
    let estimate = estimate_serialized_size(&drawn.value);
    assert_eq!(estimate.bytes % WORD_BYTES, 0, "{estimate:?}");
    assert!(estimate.bytes > framing.bytes, "{estimate:?}");
    assert_eq!(
        estimate.has_variable,
        drawn.value.0.values().any(is_open_size)
    );

    let added_name = tc.draw(field_names());
    tc.assume(!drawn.value.0.contains_key(&added_name));
    let mut grown = drawn.written;
    grown[added_name.as_str()] = tc.draw(fields(ShortNames, 0));
    let grown = parsed_format(&grown);
    let grown_estimate = estimate_serialized_size(&grown);
    assert!(grown_estimate.bytes >= estimate.bytes, "{grown_estimate:?}");
    assert_eq!(
        grown_estimate.has_variable,
        grown.0.values().any(is_open_size)
    );
}

/// The items of an array that fill whole words, whatever their width: 8
/// items of `w` bytes take `w` words.
const ITEMS_IN_WHOLE_WORDS: usize = 8;
/// The most groups of [`ITEMS_IN_WHOLE_WORDS`] items of a drawn array.
const MAX_ITEM_GROUPS: usize = 16;

/// The bytes of a scalar of `token`: the size of the Rust type it names.
fn scalar_bytes(token: &TypeToken) -> Option<usize> {
    match token {
        TypeToken::Bool => Some(size_of::<bool>()),
        TypeToken::U8 => Some(size_of::<u8>()),
        TypeToken::U16 => Some(size_of::<u16>()),
        TypeToken::U32 => Some(size_of::<u32>()),
        TypeToken::U64 => Some(size_of::<u64>()),
        TypeToken::I8 => Some(size_of::<i8>()),
        TypeToken::I16 => Some(size_of::<i16>()),
        TypeToken::I32 => Some(size_of::<i32>()),
        TypeToken::I64 => Some(size_of::<i64>()),
        TypeToken::F32 => Some(size_of::<f32>()),
        TypeToken::F64 => Some(size_of::<f64>()),
        TypeToken::String | TypeToken::Bytes | TypeToken::Time => None,
    }
}

/// Items of an array of the size property: a token, as a type name or a
/// primitive, or an object of one or more fields.
fn draw_items(tc: &TestCase) -> SchemaType {
    match tc.draw(gs::integers::<u8>().max_value(2)) {
        0 => SchemaType::Type(tc.draw(type_tokens())),
        1 => SchemaType::Primitive(PrimitiveSchema::of(tc.draw(type_tokens()))),
        _ => object(draw_fields(tc, 1, 1)),
    }
}

#[hegel::test]
fn an_array_of_8k_items_costs_k_times_an_array_of_8_beyond_the_array_of_none(tc: TestCase) {
    let items = draw_items(&tc);
    let groups = tc.draw(
        gs::integers::<usize>()
            .min_value(1)
            .max_value(MAX_ITEM_GROUPS),
    );
    let bytes_of = |length: usize| {
        let field = fixed_length_array(items.clone(), length);
        let format = MessageFormat(IndexMap::from([("items".to_owned(), field)]));
        estimate_serialized_size(&format).bytes
    };
    let none = bytes_of(0);
    let one_group = bytes_of(ITEMS_IN_WHOLE_WORDS) - none;
    assert!(
        one_group >= ITEMS_IN_WHOLE_WORDS,
        "each item costs a byte or more"
    );
    assert_eq!(
        bytes_of(ITEMS_IN_WHOLE_WORDS * groups) - none,
        groups * one_group
    );
    if let Some(bytes) = items.as_type_token().and_then(scalar_bytes) {
        assert_eq!(one_group, ITEMS_IN_WHOLE_WORDS * bytes, "{items:?}");
    }
}

/// The payload field name that transport metadata reserves
/// (`RESERVED_FIELD_NAMES` of the format rules).
const RESERVED_FIELD_NAME: &str = "instance_id";

#[hegel::test]
fn a_format_breaks_a_rule_exactly_where_it_holds_a_reserved_name_or_fixed_non_scalars(
    tc: TestCase,
) {
    let mut format = draw_format(&tc).value;
    assert_eq!(format.check_reserved_field_names(), Ok(()));
    assert_eq!(format.check_fixed_length_array_items(), Ok(()));

    let path = tc.draw(gs::sampled_from(field_paths(&format.0)));
    if tc.draw(gs::booleans()) {
        rename_field(&mut format.0, &path, RESERVED_FIELD_NAME);
        let (_, parents) = path.split_last().expect("a path names a field");
        let renamed = [parents, &[RESERVED_FIELD_NAME.to_owned()]].concat();
        assert_eq!(
            format.check_reserved_field_names(),
            Err(FormatRuleViolation::ReservedFieldName {
                field: RESERVED_FIELD_NAME.to_owned(),
                path: renamed.join("."),
            })
        );
        assert_eq!(format.check_fixed_length_array_items(), Ok(()));
    } else {
        let items = if tc.draw(gs::booleans()) {
            SchemaType::Type(tc.draw(tokens_where(|token| !token.is_scalar())))
        } else {
            object(draw_fields(&tc, MAX_NESTING, 1))
        };
        let item = items.as_type_token().map_or("object", type_token_name);
        let length = tc.draw(gs::integers::<usize>().min_value(1).max_value(MAX_LENGTH));
        *field_mut(&mut format.0, &path) = fixed_length_array(items, length);
        assert_eq!(
            format.check_fixed_length_array_items(),
            Err(FormatRuleViolation::UnsupportedFixedArrayItemType {
                field: path.join("."),
                item,
            })
        );
        assert_eq!(format.check_reserved_field_names(), Ok(()));
    }
}

// -- node configurations --

/// The text of a node configuration with `depends_on` and `interfaces`, around
/// the fields that every node configuration states.
fn node_config_text(depends_on: &Value, interfaces: &Value) -> String {
    json!({
        "peppy_schema": "node/v1",
        "manifest": {
            "name": "drawn",
            "tag": "v1",
            "description": ["A node of drawn parts."],
            "depends_on": depends_on,
        },
        "interfaces": interfaces,
        "execution": { "language": "rust", "run_cmd": ["./drawn"] },
    })
    .to_string()
}

/// A native `topics.emits` entry of `name` that carries `format`.
fn emitted_topic(name: &str, format: &Value) -> Value {
    json!({ "name": name, "description": "A drawn topic.", "message_format": format })
}

/// The text of a node configuration that emits one native topic of each
/// name and format of `topics`, in that order.
fn emitting_config_text(topics: &[(String, MessageFormat)]) -> String {
    let emits: Vec<Value> = topics
        .iter()
        .map(|(name, format)| emitted_topic(name, &json!(format)))
        .collect();
    node_config_text(&json!({}), &json!({ "topics": { "emits": emits } }))
}

/// Where a parse error inside the format of the one topic of a configuration
/// points.
const FORMAT_LOCATION: &str = "interfaces.topics.emits[0].message_format";

/// What [`config_text_with_format_text`] writes in the place of the format
/// before it puts the text of the format there.
const FORMAT_PLACEHOLDER: &str = "the format";

/// The text of a node configuration that emits one topic whose format is
/// written as `format_text`, which may write a key twice.
fn config_text_with_format_text(format_text: &str) -> String {
    let topic = emitted_topic("drawn", &json!(FORMAT_PLACEHOLDER));
    node_config_text(&json!({}), &json!({ "topics": { "emits": [topic] } }))
        .replace(&json_string(FORMAT_PLACEHOLDER), format_text)
}

/// The interfaces of the node configuration that `text` states.
fn parsed_interfaces(text: &str) -> Interfaces {
    NodeConfigParser::from_content(text)
        .unwrap_or_else(|error| panic!("{error}\n{text}"))
        .interfaces
}

/// The message format of each native topic that `interfaces` emits.
fn emitted_formats(interfaces: &Interfaces) -> Vec<&MessageFormat> {
    interfaces
        .topics
        .iter()
        .flat_map(|topics| topics.emits.iter().flatten())
        .filter_map(|topic| match topic {
            EmittedTopic::Native(native) => native.message_format.as_ref(),
            EmittedTopic::Linked(_) => None,
        })
        .collect()
}

/// The sections of the entries that a node produces: an interface, then the
/// list of its entries.
const PRODUCED_SECTIONS: [(&str, &str); 3] = [
    ("topics", "emits"),
    ("services", "exposes"),
    ("actions", "exposes"),
];

#[hegel::test]
fn a_produced_entry_name_with_no_letter_or_digit_is_refused_by_name(tc: TestCase) {
    let (interface, list) = tc.draw(gs::sampled_from(&PRODUCED_SECTIONS[..]));
    let name = tc.draw(texts_without(ascii_alphanumerics(), 0, MAX_DRAWN_TEXT));
    let entry = json!({ "name": name, "description": "A drawn entry." });
    let text = node_config_text(&json!({}), &json!({ interface: { list: [entry] } }));
    let produced = format!("{interface}.{list}");
    let written = name.trim();
    match NodeConfigParser::from_content(&text) {
        Err(ConfigError::Parsing(ParsingError::EmptyInterfaceName { section })) => {
            assert!(written.is_empty(), "{written:?}");
            assert_eq!(section, produced);
        }
        Err(ConfigError::Parsing(ParsingError::InterfaceNameWithoutLetterOrDigit {
            section,
            name,
        })) => {
            assert_eq!((section, name.as_str()), (produced, written));
        }
        other => panic!("{written:?}: {other:?}"),
    }
}

/// A pairing slot `link_id` as a document writes it: text with no character
/// that a wire segment refuses, which holds an ASCII letter or digit, between
/// drawn whitespace.
#[hegel::composite]
fn pairing_link_ids(tc: &TestCase) -> String {
    let alphanumeric = tc.draw(characters_of(&ascii_alphanumerics()));
    let text = tc.draw(texts_without(
        WIRE_SEGMENT_RESERVED_CHARS.to_owned(),
        0,
        MAX_DRAWN_TEXT,
    ));
    let core = with_inserted(tc, &text, alphanumeric);
    let padding = || gs::text().alphabet(" \t\n").max_size(2);
    format!("{}{core}{}", tc.draw(padding()), tc.draw(padding()))
}

/// The text of a node configuration with one pairing slot of `link_id`: a
/// participant slot, or an observer slot that a consumed topic taps.
fn pairing_config_text(link_id: &str, observer: bool) -> String {
    let slot = json!({ "name": "arm_link", "tag": "v1", "role": "arm", "link_id": link_id });
    if observer {
        return node_config_text(
            &json!({ "pairing_observers": [slot] }),
            &json!({ "topics": { "consumes": [{ "link_id": link_id, "name": "state" }] } }),
        );
    }
    node_config_text(&json!({ "pairings": [slot] }), &json!({}))
}

#[hegel::test]
fn a_pairing_link_id_is_refused_exactly_when_it_is_not_a_wire_segment(tc: TestCase) {
    let written = tc.draw(pairing_link_ids());
    let observer = tc.draw(gs::booleans());
    let text = pairing_config_text(&written, observer);
    let config =
        NodeConfigParser::from_content(&text).unwrap_or_else(|error| panic!("{error}\n{text}"));
    let depends_on = config.manifest.depends_on.expect("a pairing slot");
    assert_eq!(
        depends_on.pairing_link_ids().collect::<Vec<_>>(),
        [written.trim()]
    );

    let reserved = tc.draw(characters_of(WIRE_SEGMENT_RESERVED_CHARS));
    let unsafe_link_id = with_inserted(&tc, &written, reserved);
    assert_matches!(
        NodeConfigParser::from_content(&pairing_config_text(&unsafe_link_id, observer)),
        Err(ConfigError::Parsing(ParsingError::PairingLinkIdReservedChar { link_id, reserved: refused }))
            if link_id == unsafe_link_id.trim() && refused == reserved
    );

    let no_letter_or_digit = tc.draw(texts_without(ascii_alphanumerics(), 0, MAX_DRAWN_TEXT));
    assert_matches!(
        NodeConfigParser::from_content(&pairing_config_text(&no_letter_or_digit, observer)),
        Err(ConfigError::Parsing(ParsingError::CannotParseConfig(message)))
            if message.contains(".link_id")
    );
}

/// The hexadecimal digits that a clock `link_id` gives its incarnation: those
/// of a whole `u64`.
const INCARNATION_HEX_DIGITS: usize = 16;

#[hegel::test]
fn the_link_id_of_a_clock_domain_is_a_wire_segment_of_its_name_and_incarnation(tc: TestCase) {
    let machine_names = || {
        gs::text()
            .alphabet(ALLOWED_CONFIG_CHARS)
            .min_size(1)
            .max_size(MAX_CORE_NODE_NAME_LEN)
    };
    let name = Name::new(tc.draw(machine_names())).expect("the alphabet is a name's");
    let core_node = tc.draw(machine_names());
    tc.assume(core_node != SELF_CORE_NODE);
    let incarnation = tc.draw(
        gs::integers::<u64>()
            .min_value(1)
            .max_value(ClockIncarnation::MAX),
    );
    let domain = ClockDomainId::new(
        name.clone(),
        CoreNodeName::new(core_node).expect("the alphabet is a core node name's"),
        ClockIncarnation::try_from(incarnation).expect("in range"),
    );
    let link_id = domain.link_id();
    assert_eq!(wire_segment_reserved_char(&link_id), None, "{link_id}");
    let (written_name, hex) = link_id.rsplit_once('_').expect("a name and an incarnation");
    assert_eq!(written_name, name.as_str());
    assert_eq!(hex.len(), INCARNATION_HEX_DIGITS, "{link_id}");
    assert_eq!(u64::from_str_radix(hex, 16), Ok(incarnation));
}

/// The longest span of characters that one edit of an example removes,
/// copies or inserts.
const MAX_EDIT_SPAN: usize = 16;

/// The text of each example node configuration, in path order.
fn example_texts() -> Vec<String> {
    find_node_configs(&examples_root())
        .iter()
        .map(|path| fs::read_to_string(path).expect("an example is read"))
        .collect()
}

/// `text` after one to three drawn edits: a span removed, text inserted, a
/// span copied after itself, or the content of a string literal replaced.
fn edited(tc: &TestCase, text: &str) -> String {
    let mut chars: Vec<char> = text.chars().collect();
    for _ in 0..tc.draw(gs::integers::<u8>().min_value(1).max_value(3)) {
        let start = tc.draw(gs::integers::<usize>().max_value(chars.len()));
        let span = tc.draw(gs::integers::<usize>().max_value(MAX_EDIT_SPAN));
        let end = (start + span).min(chars.len());
        let quotes: Vec<usize> = (0..chars.len()).filter(|&at| chars[at] == '"').collect();
        let literals: Vec<(usize, usize)> = quotes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|[open, close]| (open + 1, *close))
            .collect();
        match tc.draw(gs::integers::<u8>().max_value(5)) {
            0 => {
                chars.drain(start..end);
            }
            1 => {
                let inserted = tc.draw(gs::text().max_size(MAX_EDIT_SPAN));
                chars.splice(start..start, inserted.chars());
            }
            2 => {
                let copy = chars[start..end].to_vec();
                chars.splice(end..end, copy);
            }
            _ if literals.is_empty() => {}
            _ => {
                let (open, close) = tc.draw(gs::sampled_from(literals));
                let content = tc.draw(gs::text().max_size(MAX_EDIT_SPAN));
                chars.splice(open..close, content.chars());
            }
        }
    }
    chars.into_iter().collect()
}

#[hegel::test]
fn the_node_config_parser_returns_on_any_text(tc: TestCase) {
    let text = if tc.draw(gs::booleans()) {
        tc.draw(gs::text())
    } else {
        let example = tc.draw(gs::sampled_from(example_texts()));
        edited(&tc, &example)
    };
    let _ = NodeConfigParser::from_content(&text);
}

// -- order and fingerprint --

/// The JSON text of `written`, a written format, with the field at `path`
/// written twice: as it is, then as `again`. A path passes on through the
/// items of an array.
fn text_with_field_twice(written: &Value, path: &[String], again: &Value) -> String {
    let Value::Object(entries) = written else {
        return written.to_string();
    };
    let is_array = entries.get("$type") == Some(&json!("array"));
    let entry = |key: &str, text: String| format!("{}:{text}", json_string(key));
    let entries: Vec<String> = entries
        .iter()
        .flat_map(|(key, field)| match path {
            _ if is_array && key == "$items" => {
                vec![entry(key, text_with_field_twice(field, path, again))]
            }
            [name] if !is_array && name == key => {
                vec![entry(key, field.to_string()), entry(key, again.to_string())]
            }
            [name, rest @ ..] if !is_array && name == key => {
                vec![entry(key, text_with_field_twice(field, rest, again))]
            }
            _ => vec![entry(key, field.to_string())],
        })
        .collect();
    format!("{{{}}}", entries.join(","))
}

/// Where a parse error points for the object of `fields` that the field
/// names `parents` lead to: the format, then each field, and the items of
/// each array among them.
fn location_of(fields: &IndexMap<String, SchemaType>, parents: &[String]) -> String {
    parents
        .iter()
        .fold(
            (FORMAT_LOCATION.to_owned(), fields),
            |(location, fields), name| {
                let field = &fields[name];
                let items = if matches!(field, SchemaType::Array(_)) {
                    ".$items"
                } else {
                    ""
                };
                let nested = nested_fields(field).expect("a parent holds fields");
                (format!("{location}.{name}{items}"), nested)
            },
        )
        .0
}

#[hegel::test]
fn a_format_that_writes_a_field_twice_is_refused_where_it_does(tc: TestCase) {
    let format = draw_format(&tc).value;
    let path = tc.draw(gs::sampled_from(field_paths(&format.0)));
    let again = tc.draw(fields(ShortNames, MAX_NESTING));
    let format_text = text_with_field_twice(&json!(format), &path, &again);
    let (name, parents) = path.split_last().expect("a path names a field");
    let expected = format!(
        "{}: duplicate object field `{name}`: write each field name once",
        location_of(&format.0, parents)
    );
    assert_matches!(
        NodeConfigParser::from_content(&config_text_with_format_text(&format_text)),
        Err(ConfigError::Parsing(ParsingError::CannotParseConfig(message))) if message.starts_with(&format!("{expected} at line ")),
        "{format_text}"
    );
}

/// Format field names that the generators can name: text with no ASCII
/// letter, digit or `$`, then an ASCII letter, then any text.
#[hegel::composite]
fn nameable_field_names(tc: &TestCase) -> String {
    let lead_excluded = format!("{}$", ascii_alphanumerics());
    let lead = tc.draw(texts_without(lead_excluded, 0, 2));
    let letter = tc.draw(characters_of(&ascii_letters()));
    let rest = tc.draw(gs::text().max_size(6));
    format!("{lead}{letter}{rest}")
}

#[hegel::test]
fn a_format_field_name_parses_exactly_when_its_first_letter_or_digit_is_a_letter(tc: TestCase) {
    let drawn = draw_format(&tc).value;
    let path = tc.draw(gs::sampled_from(field_paths(&drawn.0)));
    let name = tc.draw(nameable_field_names());
    tc.assume(
        !field_paths(&drawn.0)
            .iter()
            .any(|other| other.last() == Some(&name)),
    );
    let mut nameable = drawn.clone();
    rename_field(&mut nameable.0, &path, &name);
    let text = emitting_config_text(&[("drawn".to_owned(), nameable.clone())]);
    assert_eq!(emitted_formats(&parsed_interfaces(&text)), [&nameable]);

    let unnameable = if tc.draw(gs::booleans()) {
        format!("{}{name}", tc.draw(characters_of(DIGITS)))
    } else {
        let excluded = format!("{}$", ascii_letters());
        tc.draw(texts_without(excluded, 0, MAX_DRAWN_TEXT))
    };
    let mut refused = drawn;
    rename_field(&mut refused.0, &path, &unnameable);
    let text = emitting_config_text(&[("drawn".to_owned(), refused)]);
    assert_matches!(
        NodeConfigParser::from_content(&text),
        Err(ConfigError::Parsing(ParsingError::CannotParseConfig(message)))
            if message.starts_with(FORMAT_LOCATION)
                && message.contains(&format!("field name `{unnameable}` "))
                && message.contains(&format!("such as `f{unnameable}` at line ")),
        "{unnameable:?}"
    );
}

#[hegel::test]
fn parsing_keeps_the_written_order_of_format_fields_at_every_depth(tc: TestCase) {
    let Drawn {
        written,
        value: format,
    } = draw_format(&tc);
    let interfaces = parsed_interfaces(&emitting_config_text(&[(
        "drawn".to_owned(),
        format.clone(),
    )]));
    let parsed = emitted_formats(&interfaces);
    assert_eq!(parsed, [&format]);
    // `==` on the fields ignores their order; their paths keep it.
    assert_eq!(field_paths(&parsed[0].0), written_field_paths(&written));
}

#[hegel::test]
fn the_fingerprint_of_a_configuration_is_the_sha256_of_its_bytes(tc: TestCase) {
    let format = MessageFormat(draw_fields(&tc, 0, 2));
    let mut entries: Vec<(String, SchemaType)> = format.0.clone().into_iter().collect();
    let shift = tc.draw(
        gs::integers::<usize>()
            .min_value(1)
            .max_value(entries.len() - 1),
    );
    entries.rotate_left(shift);
    let reordered = MessageFormat(entries.into_iter().collect());
    let text = emitting_config_text(&[("drawn".to_owned(), format)]);
    let reordered_text = emitting_config_text(&[("drawn".to_owned(), reordered)]);

    let fingerprint = fingerprint_for_bytes(text.as_bytes());
    let sha256: String = Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(fingerprint, sha256);
    let manifest = ManifestFingerprint::of_bytes(text.as_bytes());
    assert_eq!(manifest.as_str(), fingerprint);
    assert_eq!(
        ManifestFingerprint::parse(&fingerprint.to_uppercase()),
        Ok(manifest)
    );
    let reordered_fingerprint = fingerprint_for_bytes(reordered_text.as_bytes());
    assert_ne!(reordered_fingerprint, fingerprint);

    let dir = tempfile::tempdir().expect("a scratch directory");
    let config = dir.path().join(NODE_CONFIG_FILE);
    fs::write(&config, &text).expect("the configuration is written");
    generate_node_config_fingerprint(&config, PEPPYGEN_OUTPUT_PATH).unwrap();
    assert_eq!(
        read_codegen_fingerprint(&config, PEPPYGEN_OUTPUT_PATH).unwrap(),
        fingerprint
    );
    assert_eq!(
        RuntimeConfig::generate_peppy_config_fingerprint(&config).unwrap(),
        fingerprint
    );
    verify_codegen_fingerprint(&config, PEPPYGEN_OUTPUT_PATH).unwrap();
    fs::write(&config, &reordered_text).expect("the configuration is written");
    assert_matches!(
        verify_codegen_fingerprint(&config, PEPPYGEN_OUTPUT_PATH),
        Err(ConfigError::FingerprintMismatch { expected, actual })
            if expected == fingerprint && actual == reordered_fingerprint
    );
}
