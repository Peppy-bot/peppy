//! Operational policies shared by the `mcp_exposure/v1` document model and
//! the exposure bundle: freshness, update rate, image representation, size
//! handling, and operation kinds.

use serde::{Deserialize, Deserializer, Serialize, de};
use std::num::NonZeroU64;

/// How old a snapshot may grow before a read reports it as stale, in
/// milliseconds.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FreshnessPolicy {
    pub max_age_ms: NonZeroU64,
}

/// Cap on how often the published snapshot refreshes and notifies
/// subscribers. Messages arriving faster than this are dropped before any
/// decoding or transcoding runs.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct UpdatePolicy {
    pub max_hz: MaxHz,
}

/// A positive, finite rate in hertz.
#[derive(Debug, Clone, Copy, Serialize, PartialEq)]
#[serde(transparent)]
pub struct MaxHz(f64);

impl MaxHz {
    /// Accepts a finite value greater than zero.
    pub fn new(value: f64) -> Result<Self, String> {
        if !value.is_finite() || value <= 0.0 {
            return Err("`max_hz` must be a finite value greater than zero".to_string());
        }
        Ok(Self(value))
    }

    pub fn get(self) -> f64 {
        self.0
    }
}

impl<'de> Deserialize<'de> for MaxHz {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Self::new(f64::deserialize(deserializer)?).map_err(de::Error::custom)
    }
}

/// What the runtime does when the final serialized content of a resource
/// snapshot or a tool answer exceeds `max_result_bytes`: re-encode the image
/// small enough to fit, or report the read or the call as failed.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum OversizePolicy {
    Downscale,
    Reject,
}

/// The policies that shape the content a client receives, read off the
/// entry that carries them: the image representation a frame is published
/// under, the cap on the size of the content, and what is done when the
/// cap is exceeded. A topic's snapshot and a service's answer take them
/// alike, and the rules the three follow together are checked here once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentPolicies<'a> {
    pub representation: Option<&'a ImageRepresentation>,
    pub max_result_bytes: Option<NonZeroU64>,
    pub on_oversize: Option<OversizePolicy>,
}

impl ContentPolicies<'_> {
    /// The document-level rules the three fields must satisfy together,
    /// with `context` naming the entry in every error.
    pub fn check_coherence(&self, context: &str) -> Result<(), String> {
        if self.on_oversize.is_some() && self.max_result_bytes.is_none() {
            return Err(format!(
                "{context}: `on_oversize` requires `max_result_bytes` to set the size it acts on"
            ));
        }
        if self.on_oversize == Some(OversizePolicy::Downscale)
            && !self
                .representation
                .is_some_and(|representation| representation.codec().downscales())
        {
            return Err(format!(
                "{context}: `on_oversize: \"downscale\"` requires a `jpeg`, `png` or `png16` \
                 image representation"
            ));
        }
        Ok(())
    }
}

/// Interpret an image-carrying message (a topic's message or a service's
/// response) through named members of its derived schema and publish its
/// picture in the declared codec. A frame representation publishes a
/// camera frame: frames whose encoding already matches the codec pass
/// through without transcoding. A `jpeg` representation renders colour
/// frames (`rgb8`, `bgr8`) as they are and 16-bit depth frames as the
/// greyscale picture its `depth_range` spans; a `png16` representation
/// keeps 16-bit single-channel frames losslessly; `raw` publishes the frame
/// bytes untouched. A grid representation draws a grid of cells as a
/// lossless `png` picture in the colours its `grid` names.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(try_from = "RawImageRepresentation", into = "RawImageRepresentation")]
pub enum ImageRepresentation {
    /// A frame of pixels under an encoding label.
    Frame {
        codec: FrameCodec,
        quality: Option<JpegQuality>,
        depth_range: Option<DepthRange>,
        fields: FrameFields,
    },
    /// A grid of one-byte cells, drawn as a `png` picture.
    Grid {
        grid: GridMapping,
        fields: GridFields,
    },
}

impl ImageRepresentation {
    /// The codec the picture is published in.
    pub fn codec(&self) -> ImageCodec {
        match self {
            Self::Frame { codec, .. } => ImageCodec::from(*codec),
            Self::Grid { .. } => ImageCodec::Png,
        }
    }

    /// The member that carries the frame bytes or the cells.
    pub fn data(&self) -> &str {
        match self {
            Self::Frame { fields, .. } => &fields.data,
            Self::Grid { fields, .. } => &fields.data,
        }
    }
}

/// The written form of a representation: one map of roles under `fields`,
/// the roles of a frame or of a grid as `image` names it. It serializes in
/// the order the docs write it: `image`, `quality` or `grid`, `fields`,
/// `depth_range`.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawImageRepresentation {
    image: ImageCodec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quality: Option<JpegQuality>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    grid: Option<GridMapping>,
    fields: RawImageFields,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    depth_range: Option<DepthRange>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawImageFields {
    data: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    encoding: Option<String>,
    width: String,
    height: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cell_size: Option<String>,
}

impl TryFrom<RawImageRepresentation> for ImageRepresentation {
    type Error = String;

    /// `quality` and `depth_range` belong to `jpeg`, the one codec that
    /// encodes at a quality and renders a picture from a range: `png16` is
    /// lossless and `raw` has no encode step. `grid` and the `cell_size`
    /// role belong to `png`, the one codec that draws a grid, and the
    /// `encoding` role to the frame codecs.
    fn try_from(raw: RawImageRepresentation) -> Result<Self, String> {
        raw.fields.check_roles_are_not_blank()?;
        if raw.quality.is_some() && raw.image != ImageCodec::Jpeg {
            return Err("`quality` applies only to the `jpeg` image representation".to_string());
        }
        if raw.depth_range.is_some() && raw.image != ImageCodec::Jpeg {
            return Err(
                "`depth_range` applies only to the `jpeg` image representation".to_string(),
            );
        }
        let RawImageFields {
            data,
            encoding,
            width,
            height,
            cell_size,
        } = raw.fields;
        let Some(codec) = FrameCodec::of(raw.image) else {
            const GRID: &str = "a `png` representation draws a grid of cells";
            let Some(grid) = raw.grid else {
                return Err(format!(
                    "{GRID}: add `grid: \"occupancy\"` or `grid: \"costs\"`"
                ));
            };
            if encoding.is_some() {
                return Err(format!("{GRID}: remove `encoding` from `fields`"));
            }
            let Some(cell_size) = cell_size else {
                return Err(format!("{GRID}: add `cell_size` to `fields`"));
            };
            return Ok(Self::Grid {
                grid,
                fields: GridFields {
                    data,
                    width,
                    height,
                    cell_size,
                },
            });
        };
        const FRAME: &str = "a `jpeg`, `png16` or `raw` representation publishes a frame";
        if raw.grid.is_some() {
            return Err("`grid` applies only to the `png` image representation".to_string());
        }
        if cell_size.is_some() {
            return Err(format!("{FRAME}: remove `cell_size` from `fields`"));
        }
        let Some(encoding) = encoding else {
            return Err(format!("{FRAME}: add `encoding` to `fields`"));
        };
        Ok(Self::Frame {
            codec,
            quality: raw.quality,
            depth_range: raw.depth_range,
            fields: FrameFields {
                data,
                encoding,
                width,
                height,
            },
        })
    }
}

impl From<ImageRepresentation> for RawImageRepresentation {
    fn from(representation: ImageRepresentation) -> Self {
        let image = representation.codec();
        match representation {
            ImageRepresentation::Frame {
                quality,
                depth_range,
                fields,
                ..
            } => Self {
                image,
                quality,
                fields: RawImageFields {
                    data: fields.data,
                    encoding: Some(fields.encoding),
                    width: fields.width,
                    height: fields.height,
                    cell_size: None,
                },
                depth_range,
                grid: None,
            },
            ImageRepresentation::Grid { grid, fields } => Self {
                image,
                quality: None,
                fields: RawImageFields {
                    data: fields.data,
                    encoding: None,
                    width: fields.width,
                    height: fields.height,
                    cell_size: Some(fields.cell_size),
                },
                depth_range: None,
                grid: Some(grid),
            },
        }
    }
}

impl RawImageFields {
    /// Refuses a role that names no member.
    fn check_roles_are_not_blank(&self) -> Result<(), String> {
        let roles = [
            ("data", Some(&self.data)),
            ("encoding", self.encoding.as_ref()),
            ("width", Some(&self.width)),
            ("height", Some(&self.height)),
            ("cell_size", self.cell_size.as_ref()),
        ];
        for (role, value) in roles {
            if value.is_some_and(|value| value.trim().is_empty()) {
                return Err(format!("representation field `{role}` cannot be empty"));
            }
        }
        Ok(())
    }
}

/// The published encoding of a picture. `jpeg` transcodes uncompressed
/// color frames, and 16-bit depth frames under a `depth_range`; `png`
/// draws a grid of cells as an 8-bit RGB picture; `png16` transcodes
/// 16-bit single-channel frames (a depth map) losslessly; `raw` passes
/// frame bytes through untouched and is the explicit opt-in for
/// uncompressed data.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ImageCodec {
    Jpeg,
    Png,
    Png16,
    Raw,
}

impl ImageCodec {
    /// Whether the runtime can re-encode a picture of this codec at a
    /// smaller size, which `on_oversize: "downscale"` asks for.
    pub fn downscales(self) -> bool {
        matches!(self, Self::Jpeg | Self::Png | Self::Png16)
    }

    /// Whether a frame of this codec is an image: its MIME type is of the
    /// `image` type, which an MCP image block takes. A `raw` frame is bytes of
    /// no image type: a tool answers with it as an embedded resource.
    pub fn is_image(self) -> bool {
        self.mime_type().starts_with("image/")
    }

    /// The MIME type of the bytes a picture of this codec is published as.
    pub fn mime_type(self) -> &'static str {
        match self {
            Self::Jpeg => "image/jpeg",
            Self::Png | Self::Png16 => "image/png",
            Self::Raw => "application/octet-stream",
        }
    }
}

/// The codecs a frame representation publishes a frame in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameCodec {
    Jpeg,
    Png16,
    Raw,
}

impl FrameCodec {
    /// The frame codec `codec` names; `None` for `png`, which draws a grid.
    fn of(codec: ImageCodec) -> Option<Self> {
        match codec {
            ImageCodec::Jpeg => Some(Self::Jpeg),
            ImageCodec::Png16 => Some(Self::Png16),
            ImageCodec::Raw => Some(Self::Raw),
            ImageCodec::Png => None,
        }
    }
}

impl From<FrameCodec> for ImageCodec {
    fn from(codec: FrameCodec) -> Self {
        match codec {
            FrameCodec::Jpeg => Self::Jpeg,
            FrameCodec::Png16 => Self::Png16,
            FrameCodec::Raw => Self::Raw,
        }
    }
}

/// What the cells of a grid hold, which sets the colours they are drawn
/// in. `occupancy`: `nav_msgs/OccupancyGrid` data, 0 to 100 and 255 for
/// unknown (-1), in RViz's map colours. `costs`: Nav2 costs, 0 to 255, in
/// RViz's costmap colours after Nav2's costmap publisher maps them to 0 to
/// 100, and unknown (255) to -1.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum GridMapping {
    Occupancy,
    Costs,
}

/// JPEG quality between 1 and 100.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(transparent)]
pub struct JpegQuality(u8);

impl JpegQuality {
    /// Accepts a quality between 1 and 100 inclusive.
    pub fn new(value: u8) -> Result<Self, String> {
        if !(1..=100).contains(&value) {
            return Err(format!("`quality` must be between 1 and 100, got {value}"));
        }
        Ok(Self(value))
    }

    pub fn get(self) -> u8 {
        self.0
    }
}

impl<'de> Deserialize<'de> for JpegQuality {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Self::new(u8::deserialize(deserializer)?).map_err(de::Error::custom)
    }
}

/// The readings a `z16` depth frame's greyscale picture spans, in the
/// frame's own counts (the stream's depth unit per count). A reading at
/// `near` or nearer renders white, one at `far` or farther black, readings
/// between them in linear proportion, and 0, a pixel with no reading,
/// black. Fixed by the exposure rather than stretched per frame, so one
/// shade means one distance on every frame a client reads.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(try_from = "RawDepthRange")]
pub struct DepthRange {
    near: u16,
    far: u16,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDepthRange {
    near: u16,
    far: u16,
}

impl DepthRange {
    /// Accepts a `near` above 0, the no-reading value, and below `far`.
    pub fn new(near: u16, far: u16) -> Result<Self, String> {
        if near == 0 {
            return Err(
                "`depth_range.near` must be above 0, the value of a pixel with no reading"
                    .to_string(),
            );
        }
        if near >= far {
            return Err(format!(
                "`depth_range.near` must be below `depth_range.far`, got {near} and {far}"
            ));
        }
        Ok(Self { near, far })
    }

    pub fn near(self) -> u16 {
        self.near
    }

    pub fn far(self) -> u16 {
        self.far
    }
}

impl TryFrom<RawDepthRange> for DepthRange {
    type Error = String;

    fn try_from(raw: RawDepthRange) -> Result<Self, String> {
        Self::new(raw.near, raw.far)
    }
}

/// Which members of the derived schema carry the frame bytes, encoding
/// label, and dimensions. Validation against the contract checks that each
/// names a real member with the right type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameFields {
    pub data: String,
    pub encoding: String,
    pub width: String,
    pub height: String,
}

/// Which members of the derived schema carry the cells, the columns and
/// rows of the grid, and the side of a cell. Validation against the
/// contract checks that each names a real member with the right type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GridFields {
    pub data: String,
    pub width: String,
    pub height: String,
    pub cell_size: String,
}

/// Whether the tool observes or changes the system. Long-running work is an
/// action, so a service is either `read_only` or `mutating`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ServiceOperation {
    ReadOnly,
    Mutating,
}

/// Actions are long-running by definition; the field states it explicitly in
/// the document.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ActionOperation {
    LongRunning,
}

/// What bounds the goal behind an action-backed tool. An action entry
/// declares exactly one of the two fields the variants are written as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoalBound {
    /// `deadline_ms`: the goal reaches its terminal result within this many
    /// milliseconds of its start, whatever it reports on the way.
    WholeGoal { deadline_ms: NonZeroU64 },
    /// `progress_timeout_ms`: the goal goes at most this many milliseconds
    /// without a sign of progress. The signs are the goal's admission, each
    /// feedback message, and the end of its feedback stream, after which
    /// the result gets one window of its own, so only an action that
    /// declares feedback can take this bound.
    Progress { window_ms: NonZeroU64 },
}

impl GoalBound {
    /// The bound from the two fields an entry declares it with, exactly one
    /// of which is set. `owner` names the entry in the error, for example
    /// "action `load_scene`".
    pub(crate) fn from_fields(
        owner: &str,
        deadline_ms: Option<NonZeroU64>,
        progress_timeout_ms: Option<NonZeroU64>,
    ) -> Result<Self, String> {
        const CHOICE: &str = "declare exactly one: `deadline_ms` bounds the whole goal, \
                              `progress_timeout_ms` the time the goal may go without a sign of \
                              progress";
        match (deadline_ms, progress_timeout_ms) {
            (Some(deadline_ms), None) => Ok(Self::WholeGoal { deadline_ms }),
            (None, Some(window_ms)) => Ok(Self::Progress { window_ms }),
            (Some(_), Some(_)) => Err(format!(
                "{owner} declares both `deadline_ms` and `progress_timeout_ms`; {CHOICE}"
            )),
            (None, None) => Err(format!(
                "{owner} declares neither `deadline_ms` nor `progress_timeout_ms`; {CHOICE}"
            )),
        }
    }

    /// Refuses a confirmation gate in front of a progress-bound goal: the
    /// wait for the confirmation is no progress of the goal, and nothing
    /// would bound it. `owner` names the entry in the error, for example
    /// "target `recorder` action `record_episode`".
    pub(crate) fn check_confirmation(
        self,
        owner: &str,
        confirmation_required: bool,
    ) -> Result<(), String> {
        match (self, confirmation_required) {
            (Self::Progress { .. }, true) => Err(format!(
                "{owner}: `confirmation_required` cannot go with `progress_timeout_ms`: the wait \
                 for the confirmation is no progress of the goal, and nothing would bound it; \
                 bound the goal with `deadline_ms`"
            )),
            (Self::WholeGoal { .. }, _) | (Self::Progress { .. }, false) => Ok(()),
        }
    }

    /// The two fields the bound is written as: `(deadline_ms,
    /// progress_timeout_ms)`, exactly one of them set.
    pub(crate) fn to_fields(self) -> (Option<NonZeroU64>, Option<NonZeroU64>) {
        match self {
            Self::WholeGoal { deadline_ms } => (Some(deadline_ms), None),
            Self::Progress { window_ms } => (None, Some(window_ms)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn max_hz_accepts_positive_finite_rates() {
        let parsed: MaxHz = serde_json::from_str("2.5").expect("valid rate");
        assert_eq!(parsed.get(), 2.5);
        assert_eq!(MaxHz::new(0.25).expect("valid rate").get(), 0.25);
    }

    #[test]
    fn max_hz_rejects_zero_negative_and_non_finite_rates() {
        for raw in ["0", "-1"] {
            let error = serde_json::from_str::<MaxHz>(raw)
                .expect_err("rate should be rejected")
                .to_string();
            assert!(
                error.contains("`max_hz` must be a finite value greater than zero"),
                "unexpected error for {raw}: {error}"
            );
        }
        MaxHz::new(f64::INFINITY).expect_err("non-finite rates should be rejected");
        MaxHz::new(f64::NAN).expect_err("non-finite rates should be rejected");
    }

    #[test]
    fn jpeg_quality_accepts_the_full_range_and_rejects_outside_it() {
        assert_eq!(JpegQuality::new(1).expect("valid quality").get(), 1);
        assert_eq!(JpegQuality::new(100).expect("valid quality").get(), 100);
        for raw in ["0", "101"] {
            let error = serde_json::from_str::<JpegQuality>(raw)
                .expect_err("quality should be rejected")
                .to_string();
            assert!(
                error.contains("`quality` must be between 1 and 100"),
                "unexpected error for {raw}: {error}"
            );
        }
    }

    /// The roles of a frame carried in members named `frame`, `encoding`,
    /// `w` and `h`.
    const FRAME_FIELDS: &str =
        r#""fields": {"data": "frame", "encoding": "encoding", "width": "w", "height": "h"}"#;

    /// The roles of a grid carried in members named `cells`, `columns`,
    /// `rows` and `cell_size_m`.
    const GRID_FIELDS: &str = r#""fields": {"data": "cells", "width": "columns", "height": "rows", "cell_size": "cell_size_m"}"#;

    /// The written roles of `codec`: a grid's for `png`, a frame's for the
    /// others.
    fn fields_of(codec: &str) -> String {
        match codec {
            "png" => format!(r#"{GRID_FIELDS}, "grid": "costs""#),
            _ => FRAME_FIELDS.to_string(),
        }
    }

    /// The `quality` and `depth_range` of a frame representation.
    fn frame_options(
        representation: &ImageRepresentation,
    ) -> (Option<JpegQuality>, Option<DepthRange>) {
        match representation {
            ImageRepresentation::Frame {
                quality,
                depth_range,
                ..
            } => (*quality, *depth_range),
            ImageRepresentation::Grid { .. } => panic!("expected a frame, got {representation:?}"),
        }
    }

    /// The error parsing `json` as a representation gives.
    fn representation_error(json: &str) -> String {
        serde_json::from_str::<ImageRepresentation>(json)
            .expect_err("the representation should be refused")
            .to_string()
    }

    #[test]
    fn image_representation_accepts_quality_only_for_jpeg() {
        let fields = FRAME_FIELDS;
        let jpeg: ImageRepresentation =
            serde_json::from_str(&format!(r#"{{"image": "jpeg", "quality": 80, {fields}}}"#))
                .expect("jpeg carries a quality");
        assert_eq!(frame_options(&jpeg).0.map(JpegQuality::get), Some(80));
        let raw: ImageRepresentation =
            serde_json::from_str(&format!(r#"{{"image": "raw", {fields}}}"#))
                .expect("raw without a quality is the normal raw representation");
        assert_eq!(frame_options(&raw).0, None);

        for codec in ["raw", "png16", "png"] {
            let fields = fields_of(codec);
            let error = serde_json::from_str::<ImageRepresentation>(&format!(
                r#"{{"image": "{codec}", "quality": 80, {fields}}}"#
            ))
            .expect_err("only jpeg encodes at a quality")
            .to_string();
            assert!(
                error.contains("`quality` applies only to the `jpeg`"),
                "{codec}: unexpected error: {error}"
            );
        }
    }

    #[test]
    fn each_codec_publishes_its_frames_under_its_own_mime_type() {
        assert_eq!(ImageCodec::Jpeg.mime_type(), "image/jpeg");
        assert_eq!(ImageCodec::Png.mime_type(), "image/png");
        assert_eq!(ImageCodec::Png16.mime_type(), "image/png");
        assert_eq!(ImageCodec::Raw.mime_type(), "application/octet-stream");
    }

    #[test]
    fn a_codec_is_an_image_when_its_mime_type_is_of_the_image_type() {
        assert!(ImageCodec::Jpeg.is_image());
        assert!(ImageCodec::Png.is_image());
        assert!(ImageCodec::Png16.is_image());
        assert!(!ImageCodec::Raw.is_image());
    }

    #[test]
    fn depth_range_accepts_a_near_above_zero_and_below_far() {
        let parsed: DepthRange =
            serde_json::from_str(r#"{"near": 100, "far": 10000}"#).expect("valid range");
        assert_eq!((parsed.near(), parsed.far()), (100, 10000));
        assert_eq!(parsed, DepthRange::new(100, 10000).expect("valid range"));
    }

    #[test]
    fn depth_range_rejects_a_zero_near_and_a_near_not_below_far() {
        let error = serde_json::from_str::<DepthRange>(r#"{"near": 0, "far": 10}"#)
            .expect_err("0 is the no-reading value")
            .to_string();
        assert!(
            error.contains("`depth_range.near` must be above 0"),
            "unexpected error: {error}"
        );
        for raw in [r#"{"near": 10, "far": 10}"#, r#"{"near": 11, "far": 10}"#] {
            let error = serde_json::from_str::<DepthRange>(raw)
                .expect_err("near must be below far")
                .to_string();
            assert!(
                error.contains("`depth_range.near` must be below `depth_range.far`"),
                "unexpected error for {raw}: {error}"
            );
        }
        serde_json::from_str::<DepthRange>(r#"{"near": 1, "far": 10, "unit": 0.001}"#)
            .expect_err("a range carries only its two ends");
    }

    #[test]
    fn every_codec_but_raw_downscales() {
        assert!(ImageCodec::Jpeg.downscales());
        assert!(ImageCodec::Png.downscales());
        assert!(ImageCodec::Png16.downscales());
        assert!(!ImageCodec::Raw.downscales());
    }

    #[test]
    fn image_representation_accepts_depth_range_only_for_jpeg() {
        let fields = FRAME_FIELDS;
        let range = r#""depth_range": {"near": 100, "far": 10000}"#;
        let jpeg: ImageRepresentation =
            serde_json::from_str(&format!(r#"{{"image": "jpeg", {range}, {fields}}}"#))
                .expect("jpeg carries a depth range");
        assert_eq!(
            frame_options(&jpeg).1,
            Some(DepthRange::new(100, 10000).expect("valid range"))
        );
        let without: ImageRepresentation =
            serde_json::from_str(&format!(r#"{{"image": "jpeg", {fields}}}"#))
                .expect("a colour-only representation declares no range");
        assert_eq!(frame_options(&without).1, None);

        for codec in ["raw", "png16", "png"] {
            let fields = fields_of(codec);
            let error = serde_json::from_str::<ImageRepresentation>(&format!(
                r#"{{"image": "{codec}", {range}, {fields}}}"#
            ))
            .expect_err("only jpeg renders a picture a range could span")
            .to_string();
            assert!(
                error.contains("`depth_range` applies only to the `jpeg`"),
                "{codec}: unexpected error: {error}"
            );
        }
    }

    #[test]
    fn image_representation_rejects_blank_roles() {
        let error = representation_error(
            r#"{"image": "jpeg", "fields": {"data": "frame", "encoding": " ", "width": "w", "height": "h"}}"#,
        );
        assert!(error.contains("representation field `encoding` cannot be empty"));
        let error = representation_error(
            r#"{"image": "png", "grid": "costs", "fields": {"data": "cells", "width": "columns", "height": "rows", "cell_size": ""}}"#,
        );
        assert!(error.contains("representation field `cell_size` cannot be empty"));
    }

    #[test]
    fn a_png_representation_parses_a_grid() {
        for (mapping, grid) in [
            ("occupancy", GridMapping::Occupancy),
            ("costs", GridMapping::Costs),
        ] {
            let representation: ImageRepresentation = serde_json::from_str(&format!(
                r#"{{"image": "png", {GRID_FIELDS}, "grid": "{mapping}"}}"#
            ))
            .expect("png draws a grid");
            assert_eq!(
                representation,
                ImageRepresentation::Grid {
                    grid,
                    fields: GridFields {
                        data: "cells".to_string(),
                        width: "columns".to_string(),
                        height: "rows".to_string(),
                        cell_size: "cell_size_m".to_string(),
                    },
                }
            );
            assert_eq!(representation.codec(), ImageCodec::Png);
            assert_eq!(representation.data(), "cells");
        }
    }

    #[test]
    fn a_representation_serializes_in_the_order_it_is_written() {
        for written in [
            r#"{"image":"jpeg","quality":80,"fields":{"data":"frame","encoding":"encoding","width":"w","height":"h"},"depth_range":{"near":100,"far":10000}}"#,
            r#"{"image":"raw","fields":{"data":"frame","encoding":"encoding","width":"w","height":"h"}}"#,
            r#"{"image":"png","grid":"occupancy","fields":{"data":"cells","width":"columns","height":"rows","cell_size":"cell_size_m"}}"#,
        ] {
            let representation: ImageRepresentation =
                serde_json::from_str(written).expect("a representation");
            assert_eq!(
                serde_json::to_string(&representation).expect("serializes"),
                written
            );
        }
    }

    #[test]
    fn a_png_representation_needs_a_grid_and_the_roles_of_a_grid() {
        let refusals = [
            (
                format!(r#"{{"image": "png", {GRID_FIELDS}}}"#),
                "a `png` representation draws a grid of cells: add `grid: \"occupancy\"` or \
                 `grid: \"costs\"`",
            ),
            (
                r#"{"image": "png", "grid": "costs", "fields": {"data": "cells", "encoding": "encoding", "width": "columns", "height": "rows", "cell_size": "cell_size_m"}}"#
                    .to_string(),
                "a `png` representation draws a grid of cells: remove `encoding` from `fields`",
            ),
            (
                format!(r#"{{"image": "png", "grid": "costs", {FRAME_FIELDS}}}"#),
                "a `png` representation draws a grid of cells: remove `encoding` from `fields`",
            ),
            (
                r#"{"image": "png", "grid": "costs", "fields": {"data": "cells", "width": "columns", "height": "rows"}}"#
                    .to_string(),
                "a `png` representation draws a grid of cells: add `cell_size` to `fields`",
            ),
            (
                format!(r#"{{"image": "png", "grid": "terrain", {GRID_FIELDS}}}"#),
                "unknown variant `terrain`, expected `occupancy` or `costs`",
            ),
            (
                r#"{"image": "png", "grid": "costs", "fields": {"data": "cells", "width": "columns", "height": "rows", "cell_size": "cell_size_m", "resolution": "r"}}"#
                    .to_string(),
                "unknown field `resolution`",
            ),
        ];
        for (json, expected) in refusals {
            let error = representation_error(&json);
            assert!(
                error.contains(expected),
                "{json}: unexpected error: {error}"
            );
        }
    }

    #[test]
    fn a_frame_representation_takes_no_grid_and_needs_the_roles_of_a_frame() {
        for codec in ["jpeg", "png16", "raw"] {
            let grid = representation_error(&format!(
                r#"{{"image": "{codec}", "grid": "occupancy", {FRAME_FIELDS}}}"#
            ));
            assert!(
                grid.contains("`grid` applies only to the `png` image representation"),
                "{codec}: unexpected error: {grid}"
            );
            let cell_size = representation_error(&format!(
                r#"{{"image": "{codec}", "fields": {{"data": "frame", "encoding": "encoding", "width": "w", "height": "h", "cell_size": "c"}}}}"#
            ));
            assert!(
                cell_size.contains(
                    "a `jpeg`, `png16` or `raw` representation publishes a frame: remove \
                     `cell_size` from `fields`"
                ),
                "{codec}: unexpected error: {cell_size}"
            );
            let no_encoding = representation_error(&format!(
                r#"{{"image": "{codec}", "fields": {{"data": "frame", "width": "w", "height": "h"}}}}"#
            ));
            assert!(
                no_encoding.contains(
                    "a `jpeg`, `png16` or `raw` representation publishes a frame: add \
                     `encoding` to `fields`"
                ),
                "{codec}: unexpected error: {no_encoding}"
            );
        }
    }

    #[test]
    fn operations_serialize_in_snake_case() {
        assert_eq!(
            serde_json::to_string(&ServiceOperation::ReadOnly).expect("serializes"),
            "\"read_only\""
        );
        assert_eq!(
            serde_json::to_string(&ActionOperation::LongRunning).expect("serializes"),
            "\"long_running\""
        );
        assert_eq!(
            serde_json::to_string(&OversizePolicy::Downscale).expect("serializes"),
            "\"downscale\""
        );
    }
}
