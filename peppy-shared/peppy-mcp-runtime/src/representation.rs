//! Topic snapshot policies: image representation and result-size handling.
//!
//! `apply_content_policies` runs after the update-rate gate admitted a
//! message and the bridge decoded it to canonical JSON, and on the answer
//! of a service exposed under a representation. It transcodes
//! image-carrying snapshots to the declared codec: under `jpeg`, colour
//! frames as they are and 16-bit depth frames as a greyscale picture; under
//! `png16`, 16-bit single-channel frames such as a depth map losslessly;
//! under `png`, a grid of cells as a picture in RViz's map or costmap
//! colours. It then splits the snapshot into the content a read serves: the
//! document, which is the message as JSON, and under a representation the
//! blob, which is the encoded picture the document then leaves out. It
//! enforces `max_result_bytes` on that content, downscaling or rejecting
//! oversize snapshots as the exposure declares: a frame is resampled, and a
//! grid is reduced cell by cell and drawn again.

use crate::error::PublishError;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{
    DynamicImage, EncodableLayout, ExtendedColorType, GrayImage, ImageBuffer, ImageFormat, Luma,
    PixelWithColorType, Rgb, RgbImage,
};
use peppy_mcp_catalog::{
    ContentPolicies, DepthRange, FrameCodec, FrameFields, GridFields, GridMapping, ImageCodec,
    ImageRepresentation, JpegQuality, OversizePolicy, ResourcePolicies,
};
use serde_json::Value;
use std::borrow::Cow;
use std::io::Cursor;

/// Quality used when an exposure declares a jpeg representation without an
/// explicit `quality`.
pub(crate) const DEFAULT_JPEG_QUALITY: u8 = 80;

/// The MIME type of a snapshot's document.
pub(crate) const DOCUMENT_MIME_TYPE: &str = "application/json";

/// Downscaling halves dimensions until the snapshot fits; below this edge
/// length it gives up and rejects instead of serving unrecognizable thumbnails.
const MIN_DOWNSCALE_EDGE: u32 = 16;

/// The lowest `occupancy` value a halved map counts as occupied:
/// `nav2_map_server`'s map saver default `occupied_thresh_default` of 0.65
/// (`map_saver.cpp`), in the 0 to 100 of the cells.
const OCCUPIED_THRESHOLD: u8 = 65;

/// The colour RViz draws an unknown cell in, -1 (255 as a byte), in the map
/// and the costmap palettes.
const UNKNOWN_COLOUR: [u8; 3] = [0x70, 0x89, 0x86];

/// The colour RViz draws the values 101 to 127 in, which neither palette
/// gives a meaning.
const ILLEGAL_POSITIVE_COLOUR: [u8; 3] = [0, 255, 0];

/// The colour a cost of 0, free space, is drawn in: white, the free colour
/// of the map palette. RViz draws it transparent over the map.
const FREE_COST_COLOUR: [u8; 3] = [255, 255, 255];

/// The colour RViz draws an inscribed cost (253, published as 99) in.
const INSCRIBED_COST_COLOUR: [u8; 3] = [0, 255, 255];

/// The colour RViz draws a lethal cost (254, published as 100) in.
const LETHAL_COST_COLOUR: [u8; 3] = [255, 0, 255];

/// Encoding labels that already carry JPEG bytes and pass through untouched.
const JPEG_ENCODINGS: [&str; 2] = ["mjpeg", "jpeg"];

/// The encoding label written after a transcode to JPEG, matching the label
/// pass-through recognizes.
const TRANSCODED_JPEG_ENCODING: &str = "mjpeg";

/// Encoding labels that already carry PNG bytes and pass through once they
/// read as 16-bit single-channel.
const PNG_ENCODINGS: [&str; 1] = ["png"];

/// The encoding label written after a transcode to PNG.
const TRANSCODED_PNG_ENCODING: &str = "png";

/// Encoding labels of one unsigned 16-bit little-endian sample per pixel: a
/// depth map in the unit its stream info reports.
const U16_ENCODINGS: [&str; 3] = ["z16", "mono16", "16UC1"];

/// A 16-bit image in memory, before it is encoded as PNG.
type Luma16Image = ImageBuffer<Luma<u16>, Vec<u16>>;

/// The content of one snapshot, as a read serves it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SnapshotContent {
    /// The message as compact JSON, without the member the blob carries.
    pub(crate) document: String,
    /// The encoded frame of a snapshot under a representation.
    pub(crate) blob: Option<Blob>,
}

/// The frame of a snapshot under a representation, in the representation's
/// codec.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Blob {
    pub(crate) codec: ImageCodec,
    /// The frame bytes as base64 text, the form a resource blob and an image
    /// block carry them in.
    pub(crate) base64: String,
}

impl Blob {
    /// The blob of a snapshot under `representation`, from the base64 text
    /// of its encoded frame.
    fn new(representation: &ImageRepresentation, base64: String) -> Self {
        Self {
            codec: representation.codec(),
            base64,
        }
    }

    /// The MIME type of the frame, the one of its codec.
    pub(crate) fn mime_type(&self) -> &'static str {
        self.codec.mime_type()
    }
}

impl SnapshotContent {
    fn new(document: &Value, blob: Option<Blob>) -> Self {
        Self {
            document: serde_json::to_string(document).expect("JSON value serializes"),
            blob,
        }
    }

    /// The bytes a read carries, which `max_result_bytes` limits: the
    /// serialized document plus the base64 text of the blob.
    fn size(&self) -> u64 {
        let blob = self.blob.as_ref().map_or(0, |blob| blob.base64.len());
        (self.document.len() + blob) as u64
    }
}

/// The MIME type a resource is listed under: its blob's under a
/// representation, its document's otherwise.
pub(crate) fn listed_mime_type(policies: &ResourcePolicies) -> &'static str {
    policies.blob_mime_type().unwrap_or(DOCUMENT_MIME_TYPE)
}

/// Applies the representation policy and the size policy to a message,
/// returning the content a read or a tool call serves. A grid of no cells
/// is the document alone, without the member that carries the cells.
pub(crate) fn apply_content_policies(
    policies: ContentPolicies<'_>,
    mut value: Value,
) -> Result<SnapshotContent, PublishError> {
    let Some(representation) = policies.representation else {
        return fit(
            policies,
            SnapshotContent::new(&value, None),
            refuse_oversize,
        );
    };
    match representation {
        ImageRepresentation::Frame {
            codec,
            quality,
            depth_range,
            fields,
        } => {
            match codec {
                FrameCodec::Raw => {}
                FrameCodec::Jpeg => transcode_jpeg(fields, *quality, *depth_range, &mut value)?,
                FrameCodec::Png16 => transcode_png16(fields, &mut value)?,
            }
            let frame = take_frame(&mut value, &fields.data)?;
            let content = SnapshotContent::new(&value, Some(Blob::new(representation, frame)));
            fit(policies, content, |content, limit| {
                match Downscale::of(*codec, *quality) {
                    Some(downscale) => downscale_frame_to_fit(
                        &downscale,
                        representation,
                        fields,
                        value,
                        content,
                        limit,
                    ),
                    None => refuse_oversize(content, limit),
                }
            })
        }
        ImageRepresentation::Grid { grid, fields } => {
            let grid = read_grid(*grid, fields, &value)?;
            remove_field(&mut value, &fields.data);
            if grid.is_empty() {
                return fit(
                    policies,
                    SnapshotContent::new(&value, None),
                    refuse_oversize,
                );
            }
            let picture = grid.picture()?;
            let content = SnapshotContent::new(&value, Some(Blob::new(representation, picture)));
            fit(policies, content, |content, limit| {
                downscale_grid_to_fit(grid, representation, fields, value, content, limit)
            })
        }
    }
}

/// `content` when it fits `max_result_bytes`. Content over the limit is
/// what `downscale` makes of it under `on_oversize: "downscale"`, and the
/// oversize error under any other policy.
fn fit(
    policies: ContentPolicies<'_>,
    content: SnapshotContent,
    downscale: impl FnOnce(SnapshotContent, u64) -> Result<SnapshotContent, PublishError>,
) -> Result<SnapshotContent, PublishError> {
    let Some(limit) = policies.max_result_bytes else {
        return Ok(content);
    };
    let limit = limit.get();
    if content.size() <= limit {
        return Ok(content);
    }
    if policies.on_oversize != Some(OversizePolicy::Downscale) {
        return refuse_oversize(content, limit);
    }
    downscale(content, limit)
}

/// The error of `content`, which exceeds `limit`.
#[expect(
    clippy::needless_pass_by_value,
    reason = "`fit` takes it as the downscale of content that does not shrink"
)]
fn refuse_oversize(content: SnapshotContent, limit: u64) -> Result<SnapshotContent, PublishError> {
    Err(PublishError::Oversize {
        size: content.size(),
        limit,
    })
}

/// The content a service tool answers under its policies: as
/// [`apply_content_policies`] builds it, except that a response whose data
/// member is the empty string carries no frame and is the document alone,
/// without that member. A service that refuses answers so, with its
/// `message`.
pub(crate) fn apply_response_policies(
    policies: ContentPolicies<'_>,
    mut value: Value,
) -> Result<SnapshotContent, PublishError> {
    let Some(representation) = policies.representation else {
        return apply_content_policies(policies, value);
    };
    let data = representation.data();
    let no_frame = value
        .get(data)
        .and_then(Value::as_str)
        .is_some_and(str::is_empty);
    if !no_frame {
        return apply_content_policies(policies, value);
    }
    remove_field(&mut value, data);
    apply_content_policies(
        ContentPolicies {
            representation: None,
            ..policies
        },
        value,
    )
}

/// Takes the encoded frame out of the snapshot as the base64 text its data
/// member carries, which leaves the document.
fn take_frame(value: &mut Value, data: &str) -> Result<String, PublishError> {
    get_str(value, data, "data")?;
    match value
        .as_object_mut()
        .and_then(|object| object.shift_remove(data))
    {
        Some(Value::String(frame)) => Ok(frame),
        _ => unreachable!("the data member was just read as a string"),
    }
}

/// The quality a `jpeg` representation encodes at.
fn jpeg_quality(quality: Option<JpegQuality>) -> u8 {
    quality.map_or(DEFAULT_JPEG_QUALITY, JpegQuality::get)
}

/// Rewrites an uncompressed frame into JPEG in place: a colour frame as it
/// is, a 16-bit depth frame as the greyscale picture the representation's
/// `depth_range` spans. A frame already labelled as JPEG passes through
/// untouched, so no decode cost is paid for producers that compress at the
/// source.
fn transcode_jpeg(
    fields: &FrameFields,
    quality: Option<JpegQuality>,
    depth_range: Option<DepthRange>,
    value: &mut Value,
) -> Result<(), PublishError> {
    let encoding = get_str(value, &fields.encoding, "encoding")?;
    if JPEG_ENCODINGS.contains(&encoding) {
        return Ok(());
    }
    let (width, height, bytes) = read_frame(value, fields)?;
    let picture = decode_frame(encoding, bytes, width, height, depth_range)?;
    let jpeg = encode_jpeg(&picture, jpeg_quality(quality))?;
    write_frame(value, fields, &jpeg, TRANSCODED_JPEG_ENCODING);
    Ok(())
}

/// Rewrites a 16-bit single-channel frame into a 16-bit PNG in place,
/// losslessly. A frame already labelled `png` passes through once it decodes
/// as 16-bit single-channel.
fn transcode_png16(fields: &FrameFields, value: &mut Value) -> Result<(), PublishError> {
    let encoding = get_str(value, &fields.encoding, "encoding")?;
    if PNG_ENCODINGS.contains(&encoding) {
        return ensure_png16(&decode_data(value, &fields.data)?);
    }
    let (width, height, bytes) = read_frame(value, fields)?;
    let png = encode_png(&pixels_as_luma16(encoding, &bytes, width, height)?)?;
    write_frame(value, fields, &png, TRANSCODED_PNG_ENCODING);
    Ok(())
}

/// The frame's declared width and height, and its bytes.
fn read_frame(value: &Value, fields: &FrameFields) -> Result<(u32, u32, Vec<u8>), PublishError> {
    let width = get_dimension(value, &fields.width, "width")?;
    let height = get_dimension(value, &fields.height, "height")?;
    Ok((width, height, decode_data(value, &fields.data)?))
}

/// Writes the encoded frame back into the snapshot under its label.
fn write_frame(value: &mut Value, fields: &FrameFields, encoded: &[u8], encoding: &str) {
    set_field(value, &fields.data, Value::String(BASE64.encode(encoded)));
    set_field(value, &fields.encoding, Value::String(encoding.to_string()));
}

/// How an oversize snapshot is shrunk under a codec that downscales.
enum Downscale {
    /// A JPEG picture, resampled and written at the representation's quality.
    Jpeg { quality: u8 },
    /// A 16-bit frame, keeping one source sample per output pixel.
    Png16,
}

impl Downscale {
    /// The downscale of a frame codec that downscales, `quality` the one a
    /// `jpeg` representation declares.
    fn of(codec: FrameCodec, quality: Option<JpegQuality>) -> Option<Self> {
        match codec {
            FrameCodec::Raw => None,
            FrameCodec::Jpeg => Some(Self::Jpeg {
                quality: jpeg_quality(quality),
            }),
            FrameCodec::Png16 => Some(Self::Png16),
        }
    }

    /// The container the snapshot's frame is decoded from.
    fn format(&self) -> ImageFormat {
        match self {
            Self::Jpeg { .. } => ImageFormat::Jpeg,
            Self::Png16 => ImageFormat::Png,
        }
    }

    /// The resampling that halves the picture.
    fn filter(&self) -> FilterType {
        match self {
            Self::Jpeg { .. } => FilterType::Triangle,
            Self::Png16 => FilterType::Nearest,
        }
    }

    /// Encodes the halved picture.
    fn encode(&self, picture: &DynamicImage) -> Result<Vec<u8>, PublishError> {
        match self {
            Self::Jpeg { quality } => encode_jpeg(picture, *quality),
            Self::Png16 => encode_png(
                picture
                    .as_luma16()
                    .expect("a png16 snapshot holds a 16-bit single-channel PNG"),
            ),
        }
    }
}

/// Halves the frame's dimensions until the snapshot's content fits the
/// limit, rewriting the blob and the document's width and height on each
/// step. A JPEG picture is resampled and keeps its colour type, so a
/// greyscale depth picture stays one channel; a 16-bit frame keeps one
/// source sample per output pixel.
fn downscale_frame_to_fit(
    downscale: &Downscale,
    representation: &ImageRepresentation,
    fields: &FrameFields,
    mut document: Value,
    mut content: SnapshotContent,
    limit: u64,
) -> Result<SnapshotContent, PublishError> {
    let frame = content
        .blob
        .as_ref()
        .expect("a snapshot under a representation holds a blob");
    let mut picture = load_image(
        &decode_base64(&frame.base64, &fields.data)?,
        downscale.format(),
    )?;
    loop {
        let (width, height) = (picture.width(), picture.height());
        if width / 2 < MIN_DOWNSCALE_EDGE || height / 2 < MIN_DOWNSCALE_EDGE {
            return refuse_oversize(content, limit);
        }
        picture = picture.resize_exact(width / 2, height / 2, downscale.filter());
        set_field(&mut document, &fields.width, Value::from(width / 2));
        set_field(&mut document, &fields.height, Value::from(height / 2));
        let frame = BASE64.encode(downscale.encode(&picture)?);
        content = SnapshotContent::new(&document, Some(Blob::new(representation, frame)));
        if content.size() <= limit {
            return Ok(content);
        }
    }
}

/// Halves the grid until the snapshot's content fits the limit, drawing
/// it again and rewriting the blob and the document's width, height and
/// cell size on each step. A halved edge under [`MIN_DOWNSCALE_EDGE`]
/// gives up and rejects, as a frame does.
fn downscale_grid_to_fit(
    mut grid: Grid,
    representation: &ImageRepresentation,
    fields: &GridFields,
    mut document: Value,
    mut content: SnapshotContent,
    limit: u64,
) -> Result<SnapshotContent, PublishError> {
    loop {
        if grid.columns.div_ceil(2) < MIN_DOWNSCALE_EDGE
            || grid.rows.div_ceil(2) < MIN_DOWNSCALE_EDGE
        {
            return refuse_oversize(content, limit);
        }
        grid = grid.halved();
        set_field(&mut document, &fields.width, Value::from(grid.columns));
        set_field(&mut document, &fields.height, Value::from(grid.rows));
        set_field(
            &mut document,
            &fields.cell_size,
            Value::from(grid.cell_size),
        );
        content = SnapshotContent::new(&document, Some(Blob::new(representation, grid.picture()?)));
        if content.size() <= limit {
            return Ok(content);
        }
    }
}

/// A grid of one-byte cells as a grid representation reads it: rows from
/// the lowest y, each row from the lowest x.
#[derive(Debug)]
struct Grid {
    mapping: GridMapping,
    cells: Vec<u8>,
    columns: u32,
    rows: u32,
    /// The side of a cell, in the unit of the member that carries it.
    cell_size: f64,
}

/// The grid the snapshot carries in the members `fields` names.
fn read_grid(
    mapping: GridMapping,
    fields: &GridFields,
    value: &Value,
) -> Result<Grid, PublishError> {
    let columns = get_dimension(value, &fields.width, "width")?;
    let rows = get_dimension(value, &fields.height, "height")?;
    let cell_size = get_number(value, &fields.cell_size, "cell_size")?;
    let cells = decode_data(value, &fields.data)?;
    check_frame_size(&cells, columns, rows, 1, "grid")?;
    Ok(Grid {
        mapping,
        cells,
        columns,
        rows,
        cell_size,
    })
}

impl Grid {
    fn is_empty(&self) -> bool {
        self.cells.is_empty()
    }

    /// The cell at `column` and `row`, counted from the lowest x and y.
    fn cell(&self, column: u32, row: u32) -> u8 {
        self.cells[row as usize * self.columns as usize + column as usize]
    }

    /// The grid as RViz draws a map, with the highest y on top
    /// (`nav2_map_server`'s map saver writes its rows so too), each cell
    /// one pixel in the colours of its mapping.
    fn render(&self) -> RgbImage {
        let colour = match self.mapping {
            GridMapping::Occupancy => occupancy_colour,
            GridMapping::Costs => cost_colour,
        };
        RgbImage::from_fn(self.columns, self.rows, |x, y| {
            Rgb(colour(self.cell(x, self.rows - 1 - y)))
        })
    }

    /// The base64 text of the grid's picture as PNG.
    fn picture(&self) -> Result<String, PublishError> {
        Ok(BASE64.encode(encode_png(&self.render())?))
    }

    /// The grid at half its size, as Nav2's costmap downsampler
    /// (`nav2_smac_planner`'s `CostmapDownsampler`) reduces a costmap by a
    /// factor of 2: each cell covers a block of 2 x 2 cells from the lowest
    /// x and y, an edge block covers the cells it holds, the counts round
    /// up, the origin stays and the cell size doubles. Each cell keeps the
    /// cell of its block that [`kept_cell`] picks.
    fn halved(&self) -> Self {
        let columns = self.columns.div_ceil(2);
        let rows = self.rows.div_ceil(2);
        let cells = (0..rows)
            .flat_map(|row| (0..columns).map(move |column| (column, row)))
            .map(|(column, row)| kept_cell(self.mapping, self.block(column, row)))
            .collect();
        Self {
            mapping: self.mapping,
            cells,
            columns,
            rows,
            cell_size: self.cell_size * 2.0,
        }
    }

    /// The cells the cell at `column` and `row` of the halved grid covers.
    fn block(&self, column: u32, row: u32) -> impl Iterator<Item = u8> {
        let columns = column * 2..(column * 2).saturating_add(2).min(self.columns);
        let rows = row * 2..(row * 2).saturating_add(2).min(self.rows);
        rows.flat_map(move |y| columns.clone().map(move |x| self.cell(x, y)))
    }
}

/// The cell a block of a halved grid keeps. `costs`: the highest cost, as
/// Nav2's costmap downsampler keeps by default, so unknown (255) wins over
/// lethal (254). `occupancy`: the cell of the highest [`OccupancyClass`],
/// and the highest value inside it, so a one-cell wall survives every
/// halving.
fn kept_cell(mapping: GridMapping, block: impl Iterator<Item = u8>) -> u8 {
    let kept = match mapping {
        GridMapping::Costs => block.max(),
        GridMapping::Occupancy => block.max_by_key(|&cell| (OccupancyClass::of(cell), cell)),
    };
    kept.expect("a block of a halved grid covers at least one cell")
}

/// The classes of an `occupancy` cell, in the order a halved map keeps
/// them. `Occupied` starts at the occupied threshold of `nav2_map_server`'s
/// map saver; at its default thresholds the saver's trinary mode
/// (`map_io.cpp`, `tryWriteMapToFile`) writes 0 to 25 as free, and 26 to 64
/// with the unknown cells.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum OccupancyClass {
    /// 0 to 64: free, or under the occupied threshold.
    Unoccupied,
    /// -1 (255 as a byte) and every value above 100.
    Unknown,
    /// [`OCCUPIED_THRESHOLD`] to 100.
    Occupied,
}

impl OccupancyClass {
    fn of(cell: u8) -> Self {
        match cell {
            0..OCCUPIED_THRESHOLD => Self::Unoccupied,
            OCCUPIED_THRESHOLD..=100 => Self::Occupied,
            101..=u8::MAX => Self::Unknown,
        }
    }
}

/// RViz's map palette (`palette_builder.cpp`, `makeMapPalette`): 0 to 100
/// from white to black, 101 to 127 green, 128 to 254 red to yellow, and
/// -1 (255) unknown.
fn occupancy_colour(cell: u8) -> [u8; 3] {
    match cell {
        0..=100 => [255 - percent_of_255(cell); 3],
        101..=127 => ILLEGAL_POSITIVE_COLOUR,
        128..=254 => illegal_negative_colour(cell),
        255 => UNKNOWN_COLOUR,
    }
}

/// The colour of a Nav2 cost: RViz's costmap palette over the value Nav2's
/// costmap publisher gives it.
fn cost_colour(cost: u8) -> [u8; 3] {
    costmap_palette(published_cost(cost))
}

/// RViz's costmap palette (`palette_builder.cpp`, `makeCostmapPalette`): 1
/// to 98 from blue to red, 99 (inscribed) cyan, 100 (lethal) purple, 101 to
/// 127 green, 128 to 254 red to yellow, and -1 (255) unknown. 0 (free) is
/// [`FREE_COST_COLOUR`].
fn costmap_palette(value: u8) -> [u8; 3] {
    match value {
        0 => FREE_COST_COLOUR,
        1..=98 => {
            let red = percent_of_255(value);
            [red, 0, 255 - red]
        }
        99 => INSCRIBED_COST_COLOUR,
        100 => LETHAL_COST_COLOUR,
        101..=127 => ILLEGAL_POSITIVE_COLOUR,
        128..=254 => illegal_negative_colour(value),
        255 => UNKNOWN_COLOUR,
    }
}

/// `255 * value / 100` in integers, the shade RViz gives a value of 0 to
/// 100.
#[expect(
    clippy::cast_possible_truncation,
    reason = "a value of at most 100 gives at most 255"
)]
fn percent_of_255(value: u8) -> u8 {
    (255 * u16::from(value) / 100) as u8
}

/// RViz's red to yellow for the values 128 to 254 of both palettes.
#[expect(
    clippy::cast_possible_truncation,
    reason = "a value of 128 to 254 gives at most 255"
)]
fn illegal_negative_colour(value: u8) -> [u8; 3] {
    let green = (255 * u16::from(value - 128) / 126) as u8;
    [255, green, 0]
}

/// The value Nav2's costmap publisher (`costmap_2d_publisher.cpp`) gives a
/// cost in the grid it publishes: 0 (free) stays 0, 1 to 252 scale to 1 to
/// 98, 253 (inscribed) is 99, 254 (lethal) 100, and 255 (unknown) -1,
/// which is 255 as a byte.
#[expect(
    clippy::cast_possible_truncation,
    reason = "a cost of 1 to 252 gives 1 to 98"
)]
fn published_cost(cost: u8) -> u8 {
    match cost {
        0 => 0,
        1..=252 => (1 + 97 * (u16::from(cost) - 1) / 251) as u8,
        253 => 99,
        254 => 100,
        255 => 255,
    }
}

/// The bytes the snapshot's data member `data` carries.
fn decode_data(value: &Value, data: &str) -> Result<Vec<u8>, PublishError> {
    decode_base64(get_str(value, data, "data")?, data)
}

/// The bytes behind the base64 text of the data member `name`.
fn decode_base64(text: &str, name: &str) -> Result<Vec<u8>, PublishError> {
    BASE64
        .decode(text.as_bytes())
        .map_err(|_| PublishError::Field {
            role: "data",
            name: name.to_string(),
            problem: "is not valid base64".to_string(),
        })
}

/// Decodes compressed frame bytes in `format`.
fn load_image(bytes: &[u8], format: ImageFormat) -> Result<DynamicImage, PublishError> {
    image::load_from_memory_with_format(bytes, format).map_err(|error| PublishError::BadFrame {
        detail: error.to_string(),
    })
}

/// Interprets raw frame bytes under their encoding label as the picture a
/// JPEG carries: `rgb8` and `bgr8` in colour, a 16-bit depth frame as the
/// greyscale picture `depth_range` spans.
fn decode_frame(
    encoding: &str,
    mut bytes: Vec<u8>,
    width: u32,
    height: u32,
    depth_range: Option<DepthRange>,
) -> Result<DynamicImage, PublishError> {
    match encoding {
        "rgb8" => pixels_as_rgb8(bytes, width, height, encoding).map(DynamicImage::ImageRgb8),
        "bgr8" => {
            for pixel in bytes.as_chunks_mut::<3>().0 {
                pixel.swap(0, 2);
            }
            pixels_as_rgb8(bytes, width, height, encoding).map(DynamicImage::ImageRgb8)
        }
        depth if U16_ENCODINGS.contains(&depth) => {
            let range = depth_range.ok_or(PublishError::DepthRangeMissing)?;
            let samples = pixels_as_luma16(encoding, &bytes, width, height)?;
            Ok(DynamicImage::ImageLuma8(depth_as_gray8(&samples, range)))
        }
        other => Err(PublishError::UnsupportedEncoding {
            encoding: other.to_string(),
        }),
    }
}

/// Refuses bytes that do not fill a `width` x `height` frame of
/// `bytes_per_pixel`. Declared dimensions are arbitrary `u32`s, so the
/// buffer size they ask for can exceed `usize`; that is a bad frame, not an
/// overflow.
fn check_frame_size(
    bytes: &[u8],
    width: u32,
    height: u32,
    bytes_per_pixel: usize,
    encoding: &str,
) -> Result<(), PublishError> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(bytes_per_pixel))
        .ok_or_else(|| PublishError::BadFrame {
            detail: format!("{width}x{height} {encoding} does not fit in memory"),
        })?;
    if bytes.len() != expected {
        return Err(PublishError::BadFrame {
            detail: format!(
                "{} bytes do not match {width}x{height} {encoding} ({expected} expected)",
                bytes.len()
            ),
        });
    }
    Ok(())
}

/// Three bytes per pixel, red first, as an RGB image.
fn pixels_as_rgb8(
    bytes: Vec<u8>,
    width: u32,
    height: u32,
    encoding: &str,
) -> Result<RgbImage, PublishError> {
    check_frame_size(&bytes, width, height, 3, encoding)?;
    RgbImage::from_raw(width, height, bytes).ok_or_else(|| PublishError::BadFrame {
        detail: format!("{width}x{height} frame does not form an image"),
    })
}

/// One little-endian `u16` sample per pixel, as a 16-bit single-channel
/// image.
fn pixels_as_luma16(
    encoding: &str,
    bytes: &[u8],
    width: u32,
    height: u32,
) -> Result<Luma16Image, PublishError> {
    if !U16_ENCODINGS.contains(&encoding) {
        return Err(PublishError::UnsupportedEncoding {
            encoding: encoding.to_string(),
        });
    }
    check_frame_size(bytes, width, height, 2, encoding)?;
    let samples = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    Luma16Image::from_raw(width, height, samples).ok_or_else(|| PublishError::BadFrame {
        detail: format!("{width}x{height} frame does not form an image"),
    })
}

/// The greyscale picture `range` spans over 16-bit depth samples.
fn depth_as_gray8(samples: &Luma16Image, range: DepthRange) -> GrayImage {
    GrayImage::from_fn(samples.width(), samples.height(), |x, y| {
        Luma([z16_shade(samples.get_pixel(x, y).0[0], range)])
    })
}

/// The shade one `z16` reading shows under `range`: white at `near` or
/// nearer, black at `far` or farther, linear between, and black for 0, a
/// pixel with no reading. Integer arithmetic, rounded to the nearest shade.
#[expect(
    clippy::cast_possible_truncation,
    reason = "the distance to `far` is at most the span, so the shade is at most 255"
)]
fn z16_shade(reading: u16, range: DepthRange) -> u8 {
    if reading == 0 {
        return 0;
    }
    let (near, far) = (u32::from(range.near()), u32::from(range.far()));
    let span = far - near;
    let distance_to_far = far - u32::from(reading).clamp(near, far);
    ((distance_to_far * 255 + span / 2) / span) as u8
}

/// Encodes a picture as JPEG in its own colour type: greyscale stays one
/// channel, anything else goes as RGB.
fn encode_jpeg(picture: &DynamicImage, quality: u8) -> Result<Vec<u8>, PublishError> {
    let (pixels, color_type): (Cow<'_, [u8]>, ExtendedColorType) = match picture {
        DynamicImage::ImageLuma8(gray) => (Cow::Borrowed(gray.as_raw()), ExtendedColorType::L8),
        DynamicImage::ImageRgb8(rgb) => (Cow::Borrowed(rgb.as_raw()), ExtendedColorType::Rgb8),
        other => (
            Cow::Owned(other.to_rgb8().into_raw()),
            ExtendedColorType::Rgb8,
        ),
    };
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, quality)
        .encode(&pixels, picture.width(), picture.height(), color_type)
        .map_err(|error| PublishError::BadFrame {
            detail: format!("jpeg encoding failed: {error}"),
        })?;
    Ok(jpeg)
}

/// Encodes a picture as PNG in its own colour type: a 16-bit
/// single-channel frame and an 8-bit RGB grid picture alike.
fn encode_png<P>(picture: &ImageBuffer<P, Vec<P::Subpixel>>) -> Result<Vec<u8>, PublishError>
where
    P: PixelWithColorType,
    [P::Subpixel]: EncodableLayout,
{
    let mut png = Cursor::new(Vec::new());
    picture
        .write_to(&mut png, ImageFormat::Png)
        .map_err(|error| PublishError::BadFrame {
            detail: format!("png encoding failed: {error}"),
        })?;
    Ok(png.into_inner())
}

/// Holds a producer's `png` frame to what `png16` serves: 16-bit
/// single-channel samples.
fn ensure_png16(bytes: &[u8]) -> Result<(), PublishError> {
    match load_image(bytes, ImageFormat::Png)? {
        DynamicImage::ImageLuma16(_) => Ok(()),
        other => Err(PublishError::BadFrame {
            detail: format!(
                "a `png` frame under `png16` holds 16-bit single-channel samples, and this one \
                 decodes as {:?}",
                other.color()
            ),
        }),
    }
}

fn get_str<'a>(value: &'a Value, name: &str, role: &'static str) -> Result<&'a str, PublishError> {
    field(value, name, role)?
        .as_str()
        .ok_or_else(|| PublishError::Field {
            role,
            name: name.to_string(),
            problem: "is not a string".to_string(),
        })
}

fn get_number(value: &Value, name: &str, role: &'static str) -> Result<f64, PublishError> {
    field(value, name, role)?
        .as_f64()
        .ok_or_else(|| PublishError::Field {
            role,
            name: name.to_string(),
            problem: "is not a number".to_string(),
        })
}

fn get_dimension(value: &Value, name: &str, role: &'static str) -> Result<u32, PublishError> {
    field(value, name, role)?
        .as_u64()
        .and_then(|dimension| u32::try_from(dimension).ok())
        .ok_or_else(|| PublishError::Field {
            role,
            name: name.to_string(),
            problem: "is not an unsigned integer dimension".to_string(),
        })
}

fn field<'a>(value: &'a Value, name: &str, role: &'static str) -> Result<&'a Value, PublishError> {
    value
        .as_object()
        .ok_or(PublishError::NotAnObject)?
        .get(name)
        .ok_or_else(|| PublishError::Field {
            role,
            name: name.to_string(),
            problem: "is absent from the snapshot".to_string(),
        })
}

fn set_field(value: &mut Value, name: &str, new_value: Value) {
    if let Some(object) = value.as_object_mut() {
        object.insert(name.to_string(), new_value);
    }
}

fn remove_field(value: &mut Value, name: &str) {
    if let Some(object) = value.as_object_mut() {
        object.shift_remove(name);
    }
}

#[cfg(test)]
#[expect(
    clippy::cast_possible_truncation,
    reason = "the test frames take the low bits of a counter"
)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::assert_matches;

    fn policies(raw: Value) -> ResourcePolicies {
        serde_json::from_value(raw).expect("valid policies")
    }

    /// The representation fields of the test frames.
    fn frame_fields() -> Value {
        json!({ "data": "frame", "encoding": "encoding", "width": "width", "height": "height" })
    }

    /// Policies under `representation`, with `max_result_bytes` and
    /// `on_oversize` when given.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "each test builds the value in the call"
    )]
    fn representation_policies(
        representation: Value,
        max_result_bytes: Option<u64>,
        on_oversize: Option<&str>,
    ) -> ResourcePolicies {
        let mut raw = json!({
            "freshness": { "max_age_ms": 2000 },
            "update": { "max_hz": 2.0 },
            "representation": representation,
        });
        if let Some(limit) = max_result_bytes {
            raw["max_result_bytes"] = json!(limit);
        }
        if let Some(policy) = on_oversize {
            raw["on_oversize"] = json!(policy);
        }
        policies(raw)
    }

    fn jpeg_policies(max_result_bytes: Option<u64>, on_oversize: Option<&str>) -> ResourcePolicies {
        representation_policies(
            json!({ "image": "jpeg", "quality": 80, "fields": frame_fields() }),
            max_result_bytes,
            on_oversize,
        )
    }

    /// A frame whose pixel bytes repeat one color triple.
    fn solid_frame(encoding: &str, triple: [u8; 3], width: u32, height: u32) -> Value {
        let bytes: Vec<u8> = (0..width * height).flat_map(|_| triple).collect();
        json!({
            "frame": BASE64.encode(&bytes),
            "encoding": encoding,
            "width": width,
            "height": height,
        })
    }

    /// A deterministic high-detail frame that JPEG cannot compress well.
    fn noisy_frame(width: u32, height: u32) -> Value {
        let bytes: Vec<u8> = Vec::from_fn(width as usize * height as usize * 3, |index| {
            ((index * 97 + index / 3 * 31) % 256) as u8
        });
        json!({
            "frame": BASE64.encode(&bytes),
            "encoding": "rgb8",
            "width": width,
            "height": height,
        })
    }

    /// A jpeg representation with the depth range the chest camera's
    /// exposure declares: 0.1 m white to 10 m black, in millimetres.
    fn depth_policies(
        max_result_bytes: Option<u64>,
        on_oversize: Option<&str>,
    ) -> ResourcePolicies {
        representation_policies(
            json!({
                "image": "jpeg",
                "quality": 80,
                "fields": frame_fields(),
                "depth_range": { "near": 100, "far": 10000 }
            }),
            max_result_bytes,
            on_oversize,
        )
    }

    fn z16_frame(readings: impl Iterator<Item = u16>, width: u32, height: u32) -> Value {
        let bytes: Vec<u8> = readings.flat_map(u16::to_le_bytes).collect();
        json!({
            "frame": BASE64.encode(&bytes),
            "encoding": "z16",
            "width": width,
            "height": height,
        })
    }

    /// A depth frame whose every pixel carries one reading.
    fn solid_depth_frame(reading: u16, width: u32, height: u32) -> Value {
        z16_frame(
            std::iter::repeat_n(reading, (width * height) as usize),
            width,
            height,
        )
    }

    /// A deterministic depth frame of readings all over the range, which
    /// JPEG cannot compress well.
    fn noisy_depth_frame(width: u32, height: u32) -> Value {
        let readings = (0..width as usize * height as usize)
            .map(|index| ((index * 97 + index / 3 * 31) % 9900 + 100) as u16);
        z16_frame(readings, width, height)
    }

    /// The document of a snapshot, parsed.
    fn document(content: &SnapshotContent) -> Value {
        serde_json::from_str(&content.document).expect("the document is JSON")
    }

    /// The frame bytes a snapshot's blob carries, held to its MIME type.
    fn blob_bytes(content: &SnapshotContent, mime_type: &str) -> Vec<u8> {
        let blob = content.blob.as_ref().expect("the snapshot holds a blob");
        assert_eq!(blob.mime_type(), mime_type);
        BASE64
            .decode(blob.base64.as_bytes())
            .expect("the blob is base64")
    }

    fn decoded_jpeg(content: &SnapshotContent) -> DynamicImage {
        image::load_from_memory_with_format(&blob_bytes(content, "image/jpeg"), ImageFormat::Jpeg)
            .expect("the blob is a JPEG")
    }

    fn decoded_gray(content: &SnapshotContent) -> GrayImage {
        match decoded_jpeg(content) {
            DynamicImage::ImageLuma8(gray) => gray,
            other => panic!("expected a one-channel picture, got {:?}", other.color()),
        }
    }

    fn png16_policies(
        max_result_bytes: Option<u64>,
        on_oversize: Option<&str>,
    ) -> ResourcePolicies {
        representation_policies(
            json!({ "image": "png16", "fields": frame_fields() }),
            max_result_bytes,
            on_oversize,
        )
    }

    /// A frame of little-endian u16 samples under `encoding`, each pixel a
    /// multiple of its index.
    fn depth_frame(encoding: &str, width: u32, height: u32) -> Value {
        let mut frame = z16_frame(
            (0..width * height).map(|index| (index * 7919) as u16),
            width,
            height,
        );
        frame["encoding"] = json!(encoding);
        frame
    }

    fn decoded_png16(content: &SnapshotContent) -> Luma16Image {
        match image::load_from_memory_with_format(
            &blob_bytes(content, "image/png"),
            ImageFormat::Png,
        )
        .expect("the blob is a PNG")
        {
            DynamicImage::ImageLuma16(samples) => samples,
            other => panic!(
                "expected a 16-bit single-channel picture, got {:?}",
                other.color()
            ),
        }
    }

    #[test]
    fn png16_transcodes_u16_frames_losslessly() {
        for encoding in U16_ENCODINGS {
            let content = apply_content_policies(
                png16_policies(None, None).content(),
                depth_frame(encoding, 8, 4),
            )
            .expect("transcodes");
            assert_eq!(
                document(&content),
                json!({ "encoding": "png", "width": 8, "height": 4 }),
                "{encoding}: the document leaves the frame out"
            );
            let decoded = decoded_png16(&content);
            assert_eq!((decoded.width(), decoded.height()), (8, 4));
            for (index, pixel) in (0_u32..).zip(decoded.pixels()) {
                assert_eq!(
                    pixel.0[0],
                    (index * 7919) as u16,
                    "{encoding} pixel {index}"
                );
            }
        }
    }

    #[test]
    fn png16_passes_png_frames_through_and_refuses_color_frames() {
        let sixteen = BASE64
            .encode(encode_png(&Luma16Image::from_pixel(1, 1, Luma([7u16]))).expect("encodes"));
        let png = json!({ "frame": sixteen, "encoding": "png", "width": 1, "height": 1 });
        let content = apply_content_policies(png16_policies(None, None).content(), png)
            .expect("a 16-bit single-channel PNG passes through");
        assert_eq!(
            content.blob,
            Some(Blob {
                codec: ImageCodec::Png16,
                base64: sixteen
            })
        );

        let mut eight = Vec::new();
        RgbImage::from_pixel(1, 1, Rgb([1, 2, 3]))
            .write_to(&mut Cursor::new(&mut eight), ImageFormat::Png)
            .expect("encodes");
        let png = json!({
            "frame": BASE64.encode(&eight), "encoding": "png", "width": 1, "height": 1,
        });
        let error = apply_content_policies(png16_policies(None, None).content(), png)
            .expect_err("an 8-bit color PNG is not a depth frame");
        assert_matches!(error, PublishError::BadFrame { .. });

        let color = solid_frame("rgb8", [1, 2, 3], 2, 2);
        let error = apply_content_policies(png16_policies(None, None).content(), color)
            .expect_err("a color frame is not a 16-bit frame");
        assert_matches!(error, PublishError::UnsupportedEncoding { encoding } if encoding == "rgb8"
        );

        let mut short = depth_frame("z16", 4, 4);
        short["frame"] = json!(BASE64.encode([0u8; 6]));
        let error = apply_content_policies(png16_policies(None, None).content(), short)
            .expect_err("a short buffer is a bad frame");
        assert_matches!(error, PublishError::BadFrame { .. });
    }

    #[test]
    fn png16_downscales_by_keeping_samples() {
        let value = depth_frame("z16", 64, 64);
        let full = apply_content_policies(png16_policies(None, None).content(), value.clone())
            .expect("transcodes");
        let limit = full.size() / 2;
        let content = apply_content_policies(
            png16_policies(Some(limit), Some("downscale")).content(),
            value,
        )
        .expect("downscales to fit");
        assert!(content.size() <= limit);
        assert_eq!(
            document(&content),
            json!({ "encoding": "png", "width": 32, "height": 32 })
        );
        let decoded = decoded_png16(&content);
        let original = |x: u32, y: u32| ((y * 64 + x) * 7919) as u16;
        for (x, y, pixel) in decoded.enumerate_pixels() {
            let block =
                [(0, 0), (1, 0), (0, 1), (1, 1)].map(|(dx, dy)| original(x * 2 + dx, y * 2 + dy));
            assert!(
                block.contains(&pixel.0[0]),
                "sample {} at ({x}, {y}) is none of the original block {block:?}",
                pixel.0[0]
            );
        }
    }

    #[test]
    fn raw_codec_passes_frames_through_untouched() {
        let raw_policies = representation_policies(
            json!({ "image": "raw", "fields": frame_fields() }),
            None,
            None,
        );
        let value = solid_frame("rgb8", [1, 2, 3], 4, 4);
        let frame = value["frame"].as_str().expect("base64 text").to_string();
        let content =
            apply_content_policies(raw_policies.content(), value).expect("raw passes through");
        assert_eq!(
            document(&content),
            json!({ "encoding": "rgb8", "width": 4, "height": 4 })
        );
        assert_eq!(
            content.blob,
            Some(Blob {
                codec: ImageCodec::Raw,
                base64: frame
            })
        );
    }

    #[test]
    fn a_snapshot_without_a_representation_is_a_document_alone() {
        let plain = policies(json!({
            "freshness": { "max_age_ms": 2000 },
            "update": { "max_hz": 2.0 },
        }));
        let value = solid_frame("rgb8", [1, 2, 3], 4, 4);
        let content = apply_content_policies(plain.content(), value.clone()).expect("publishes");
        assert_eq!(document(&content), value, "the frame stays in the document");
        assert_eq!(content.blob, None);
    }

    #[test]
    fn a_resource_is_listed_under_the_mime_type_of_its_blob_or_of_its_document() {
        assert_eq!(listed_mime_type(&jpeg_policies(None, None)), "image/jpeg");
        assert_eq!(listed_mime_type(&png16_policies(None, None)), "image/png");
        assert_eq!(
            listed_mime_type(&grid_policies("occupancy", None, None)),
            "image/png"
        );
        let plain = policies(json!({
            "freshness": { "max_age_ms": 2000 },
            "update": { "max_hz": 2.0 },
        }));
        assert_eq!(listed_mime_type(&plain), "application/json");
    }

    #[test]
    fn frames_already_jpeg_encoded_pass_through_without_transcoding() {
        let frame = BASE64.encode(b"not really a jpeg, and never decoded");
        let value = json!({ "frame": frame, "encoding": "mjpeg", "width": 4, "height": 4 });
        let content = apply_content_policies(jpeg_policies(None, None).content(), value)
            .expect("mjpeg passes through");
        assert_eq!(
            document(&content),
            json!({ "encoding": "mjpeg", "width": 4, "height": 4 })
        );
        assert_eq!(
            content.blob,
            Some(Blob {
                codec: ImageCodec::Jpeg,
                base64: frame
            })
        );
    }

    #[test]
    fn rgb8_frames_transcode_to_jpeg_and_rewrite_the_encoding() {
        let value = solid_frame("rgb8", [200, 30, 30], 8, 8);
        let content =
            apply_content_policies(jpeg_policies(None, None).content(), value).expect("transcodes");
        assert_eq!(
            document(&content),
            json!({ "encoding": "mjpeg", "width": 8, "height": 8 })
        );
        let decoded = decoded_jpeg(&content).to_rgb8();
        assert_eq!((decoded.width(), decoded.height()), (8, 8));
        let pixel = decoded.get_pixel(4, 4);
        assert!(
            pixel[0] > 150 && pixel[1] < 90 && pixel[2] < 90,
            "expected red-ish, got {pixel:?}"
        );
    }

    #[test]
    fn bgr8_frames_swap_channels_before_encoding() {
        let value = solid_frame("bgr8", [200, 30, 30], 8, 8);
        let content =
            apply_content_policies(jpeg_policies(None, None).content(), value).expect("transcodes");
        let decoded = decoded_jpeg(&content).to_rgb8();
        let pixel = decoded.get_pixel(4, 4);
        assert!(
            pixel[2] > 150 && pixel[0] < 90 && pixel[1] < 90,
            "expected blue-ish, got {pixel:?}"
        );
    }

    #[test]
    fn z16_shades_run_white_at_near_to_black_at_far_and_black_for_no_reading() {
        let range = DepthRange::new(100, 10000).expect("valid range");
        assert_eq!(z16_shade(0, range), 0);
        assert_eq!(z16_shade(100, range), 255);
        assert_eq!(z16_shade(10000, range), 0);
        // Halfway between the ends is the middle shade, rounded to nearest.
        assert_eq!(z16_shade(5050, range), 128);
        assert_eq!(z16_shade(2575, range), 191);
        // Readings beyond either end clamp to it.
        assert_eq!(z16_shade(1, range), 255);
        assert_eq!(z16_shade(u16::MAX, range), 0);
        // The full span of the wire format is a valid range.
        let widest = DepthRange::new(1, u16::MAX).expect("valid range");
        assert_eq!(z16_shade(1, widest), 255);
        assert_eq!(z16_shade(u16::MAX, widest), 0);
    }

    #[test]
    fn z16_frames_transcode_to_a_greyscale_jpeg_spanning_the_depth_range() {
        for (reading, expected_shade) in [(100u16, 255u8), (10000, 0), (0, 0), (5050, 128)] {
            let value = solid_depth_frame(reading, 8, 8);
            let content = apply_content_policies(depth_policies(None, None).content(), value)
                .expect("transcodes");
            assert_eq!(
                document(&content),
                json!({ "encoding": "mjpeg", "width": 8, "height": 8 })
            );
            let gray = decoded_gray(&content);
            assert_eq!((gray.width(), gray.height()), (8, 8));
            let shade = gray.get_pixel(4, 4)[0];
            assert!(
                shade.abs_diff(expected_shade) <= 3,
                "reading {reading} should render as shade {expected_shade}, got {shade}"
            );
        }
    }

    #[test]
    fn z16_frames_without_a_depth_range_are_refused() {
        let value = solid_depth_frame(500, 4, 4);
        let error = apply_content_policies(jpeg_policies(None, None).content(), value)
            .expect_err("no scale to render readings on");
        assert_eq!(error, PublishError::DepthRangeMissing);
    }

    #[test]
    fn a_depth_range_leaves_colour_frames_untouched() {
        let value = solid_frame("rgb8", [200, 30, 30], 8, 8);
        let content = apply_content_policies(depth_policies(None, None).content(), value)
            .expect("transcodes");
        let decoded = decoded_jpeg(&content).to_rgb8();
        let pixel = decoded.get_pixel(4, 4);
        assert!(
            pixel[0] > 150 && pixel[1] < 90 && pixel[2] < 90,
            "expected red-ish, got {pixel:?}"
        );
    }

    #[test]
    fn z16_frames_with_wrong_byte_counts_are_refused() {
        let value = json!({
            "frame": BASE64.encode([1u8, 2, 3]),
            "encoding": "z16",
            "width": 4,
            "height": 4,
        });
        let error = apply_content_policies(depth_policies(None, None).content(), value)
            .expect_err("3 bytes are not a 4x4 depth frame");
        assert_matches!(error, PublishError::BadFrame { .. }, "got {error:?}");
    }

    #[test]
    fn downscale_keeps_a_depth_picture_one_channel() {
        let value = noisy_depth_frame(128, 128);
        let full_size = apply_content_policies(depth_policies(None, None).content(), value.clone())
            .expect("transcodes")
            .size();
        let limit = full_size / 2;
        let content = apply_content_policies(
            depth_policies(Some(limit), Some("downscale")).content(),
            value,
        )
        .expect("downscale fits the frame");
        assert!(content.size() <= limit);
        let document = document(&content);
        let width = document["width"].as_u64().expect("width is rewritten");
        let height = document["height"].as_u64().expect("height is rewritten");
        assert!(
            width < 128 && height < 128,
            "dimensions should shrink, got {width}x{height}"
        );
        let gray = decoded_gray(&content);
        assert_eq!(
            (u64::from(gray.width()), u64::from(gray.height())),
            (width, height)
        );
    }

    #[test]
    fn unsupported_encodings_are_refused() {
        let value = solid_frame("yuyv", [1, 2, 3], 4, 4);
        let error = apply_content_policies(jpeg_policies(None, None).content(), value)
            .expect_err("yuyv is not transcodable");
        assert_eq!(
            error,
            PublishError::UnsupportedEncoding {
                encoding: "yuyv".to_string()
            }
        );
    }

    #[test]
    fn frames_with_wrong_byte_counts_are_refused() {
        let value = json!({
            "frame": BASE64.encode([1u8, 2, 3]),
            "encoding": "rgb8",
            "width": 4,
            "height": 4,
        });
        let error = apply_content_policies(jpeg_policies(None, None).content(), value)
            .expect_err("3 bytes are not a 4x4 frame");
        assert_matches!(error, PublishError::BadFrame { .. }, "got {error:?}");
    }

    #[test]
    fn frames_whose_dimensions_overflow_the_buffer_size_are_refused() {
        let value = json!({
            "frame": BASE64.encode([1u8, 2, 3]),
            "encoding": "rgb8",
            "width": u32::MAX,
            "height": u32::MAX,
        });
        let error = apply_content_policies(jpeg_policies(None, None).content(), value)
            .expect_err("the RGB8 buffer those dimensions ask for exceeds usize");
        assert_matches!(error, PublishError::BadFrame { .. }, "got {error:?}");
    }

    #[test]
    fn missing_and_mistyped_representation_fields_are_refused() {
        let missing = json!({ "encoding": "rgb8", "width": 4, "height": 4 });
        let error = apply_content_policies(jpeg_policies(None, None).content(), missing)
            .expect_err("data field is absent");
        assert_eq!(
            error,
            PublishError::Field {
                role: "data",
                name: "frame".to_string(),
                problem: "is absent from the snapshot".to_string(),
            }
        );

        let mistyped = json!({ "frame": 7, "encoding": "rgb8", "width": 4, "height": 4 });
        let error = apply_content_policies(jpeg_policies(None, None).content(), mistyped)
            .expect_err("data field is not a string");
        assert_eq!(
            error,
            PublishError::Field {
                role: "data",
                name: "frame".to_string(),
                problem: "is not a string".to_string(),
            }
        );
    }

    #[test]
    fn oversize_snapshots_without_a_downscale_policy_are_rejected() {
        let reject_policies = policies(json!({
            "freshness": { "max_age_ms": 2000 },
            "update": { "max_hz": 2.0 },
            "max_result_bytes": 32,
            "on_oversize": "reject",
        }));
        let value = json!({ "status": "x".repeat(64) });
        let error = apply_content_policies(reject_policies.content(), value)
            .expect_err("oversize snapshot should be rejected");
        assert_matches!(
            error,
            PublishError::Oversize { limit: 32, .. },
            "got {error:?}"
        );
    }

    #[test]
    fn the_size_limit_measures_the_document_and_the_blob_together() {
        let raw_policies = |limit: Option<u64>| {
            let on_oversize = limit.map(|_| "reject");
            representation_policies(
                json!({ "image": "raw", "fields": frame_fields() }),
                limit,
                on_oversize,
            )
        };
        let value = solid_frame("rgb8", [1, 2, 3], 4, 4);
        let unlimited =
            apply_content_policies(raw_policies(None).content(), value.clone()).expect("publishes");
        let blob = unlimited.blob.as_ref().expect("a blob").base64.len() as u64;
        let size = unlimited.document.len() as u64 + blob;
        assert_eq!(unlimited.size(), size);

        let fits = apply_content_policies(raw_policies(Some(size)).content(), value.clone())
            .expect("content of exactly the limit fits");
        assert_eq!(fits, unlimited);
        let error = apply_content_policies(raw_policies(Some(size - 1)).content(), value)
            .expect_err("the document and the blob together exceed the limit");
        assert!(blob < size - 1, "the blob alone is under the limit");
        assert_eq!(
            error,
            PublishError::Oversize {
                size,
                limit: size - 1
            }
        );
    }

    #[test]
    fn undersize_snapshots_pass_the_size_check() {
        let reject_policies = policies(json!({
            "freshness": { "max_age_ms": 2000 },
            "update": { "max_hz": 2.0 },
            "max_result_bytes": 1024,
            "on_oversize": "reject",
        }));
        let content = apply_content_policies(reject_policies.content(), json!({ "status": "ok" }))
            .expect("small snapshot fits");
        assert_eq!(
            content,
            SnapshotContent {
                document: "{\"status\":\"ok\"}".to_string(),
                blob: None
            }
        );
    }

    #[test]
    fn downscale_halves_dimensions_until_the_snapshot_fits() {
        let value = noisy_frame(128, 128);
        let full_size = apply_content_policies(jpeg_policies(None, None).content(), value.clone())
            .expect("transcodes")
            .size();
        let limit = full_size / 2;
        let content = apply_content_policies(
            jpeg_policies(Some(limit), Some("downscale")).content(),
            value,
        )
        .expect("downscale fits the frame");
        assert!(content.size() <= limit);
        let document = document(&content);
        let width = document["width"].as_u64().expect("width is rewritten");
        let height = document["height"].as_u64().expect("height is rewritten");
        assert!(
            width < 128 && height < 128,
            "dimensions should shrink, got {width}x{height}"
        );
        assert_eq!(document["encoding"], "mjpeg");
        let decoded = decoded_jpeg(&content);
        assert_eq!(
            (u64::from(decoded.width()), u64::from(decoded.height())),
            (width, height)
        );
    }

    #[test]
    fn a_response_with_a_frame_is_the_picture_and_one_without_is_the_document_alone() {
        let policies = jpeg_policies(Some(4096), Some("downscale"));
        let mut answered = solid_frame("rgb8", [200, 30, 30], 8, 8);
        answered["success"] = json!(true);
        answered["message"] = json!("");
        let content = apply_response_policies(policies.content(), answered.clone())
            .expect("the frame transcodes");
        assert_eq!(
            document(&content),
            json!({ "encoding": "mjpeg", "width": 8, "height": 8, "success": true, "message": "" })
        );
        assert_eq!(
            content,
            apply_content_policies(policies.content(), answered).expect("the frame transcodes"),
            "a response with a frame is the content a topic's snapshot would be"
        );

        let policies = jpeg_policies(Some(128), Some("downscale"));
        let refused = json!({
            "success": false,
            "message": "the simulation runs without rendering",
            "encoding": "",
            "width": 0,
            "height": 0,
            "frame": "",
        });
        let content =
            apply_response_policies(policies.content(), refused).expect("a refusal is answered");
        assert!(content.blob.is_none(), "no frame, no blob");
        assert_eq!(
            document(&content),
            json!({
                "success": false,
                "message": "the simulation runs without rendering",
                "encoding": "",
                "width": 0,
                "height": 0,
            })
        );

        // The size policy holds the document alone as it holds a picture.
        let long = json!({ "message": "x".repeat(160), "frame": "" });
        let error = apply_response_policies(policies.content(), long)
            .expect_err("160 bytes of message exceed the 128 byte limit");
        assert_matches!(
            error,
            PublishError::Oversize { limit: 128, .. },
            "got {error:?}"
        );
    }

    #[test]
    fn downscale_gives_up_below_the_minimum_edge_and_rejects() {
        let value = noisy_frame(64, 64);
        let error =
            apply_content_policies(jpeg_policies(Some(24), Some("downscale")).content(), value)
                .expect_err("24 bytes can never fit a frame");
        assert_matches!(
            error,
            PublishError::Oversize { limit: 24, .. },
            "got {error:?}"
        );
    }

    /// Policies drawing the grid of `cells`, `columns`, `rows` and
    /// `cell_size_m` under `mapping`, with `max_result_bytes` and
    /// `on_oversize` when given.
    fn grid_policies(
        mapping: &str,
        max_result_bytes: Option<u64>,
        on_oversize: Option<&str>,
    ) -> ResourcePolicies {
        representation_policies(
            json!({
                "image": "png",
                "grid": mapping,
                "fields": {
                    "data": "cells", "width": "columns", "height": "rows", "cell_size": "cell_size_m",
                },
            }),
            max_result_bytes,
            on_oversize,
        )
    }

    /// A grid message: `cells` row by row from the lowest y.
    fn grid_message(cells: &[u8], columns: u32, rows: u32, cell_size: f64) -> Value {
        json!({
            "cells": BASE64.encode(cells),
            "columns": columns,
            "rows": rows,
            "cell_size_m": cell_size,
        })
    }

    /// The picture of a grid snapshot, decoded from its PNG.
    fn decoded_rgb(content: &SnapshotContent) -> RgbImage {
        match image::load_from_memory_with_format(
            &blob_bytes(content, "image/png"),
            ImageFormat::Png,
        )
        .expect("the blob is a PNG")
        {
            DynamicImage::ImageRgb8(picture) => picture,
            other => panic!("expected an 8-bit RGB picture, got {:?}", other.color()),
        }
    }

    /// The entries both RViz palettes of `palette_builder.cpp` give the
    /// values above 100: 101 to 127 green, 128 to 254 red to yellow, and -1
    /// (255) gray-green.
    fn rviz_entry_above_100(i: usize) -> [u8; 4] {
        match i {
            101..=127 => [0, 255, 0, 255],
            128..=254 => [255, ((255 * (i - 128)) / (254 - 128)) as u8, 0, 255],
            255 => [0x70, 0x89, 0x86, 255],
            _ => panic!("{i} is a value of the 0 to 100 range"),
        }
    }

    /// `makeMapPalette(false, _)`, one RGBA entry per value.
    fn rviz_map_palette() -> [[u8; 4]; 256] {
        std::array::from_fn(|i| match i {
            0..=100 => {
                let v = (255 - (255 * i) / 100) as u8;
                [v, v, v, 255]
            }
            _ => rviz_entry_above_100(i),
        })
    }

    /// `makeCostmapPalette(false, _)`, one RGBA entry per value.
    fn rviz_costmap_palette() -> [[u8; 4]; 256] {
        std::array::from_fn(|i| match i {
            0 => [0, 0, 0, 0],
            1..=98 => {
                let v = ((255 * i) / 100) as u8;
                [v, 0, 255 - v, 255]
            }
            99 => [0, 255, 255, 255],
            100 => [255, 0, 255, 255],
            _ => rviz_entry_above_100(i),
        })
    }

    /// The RGB an RViz palette entry shows, with a transparent entry drawn
    /// white.
    fn shown(entry: [u8; 4]) -> [u8; 3] {
        match entry {
            [_, _, _, 0] => [255, 255, 255],
            [r, g, b, _] => [r, g, b],
        }
    }

    #[test]
    fn occupancy_cells_take_rviz_map_colours_cell_for_cell() {
        let palette = rviz_map_palette();
        for cell in 0..=u8::MAX {
            assert_eq!(
                occupancy_colour(cell),
                shown(palette[usize::from(cell)]),
                "cell {cell}"
            );
        }
        assert_eq!(occupancy_colour(0), [255, 255, 255]);
        assert_eq!(occupancy_colour(50), [128, 128, 128]);
        assert_eq!(occupancy_colour(100), [0, 0, 0]);
        assert_eq!(occupancy_colour(255), [0x70, 0x89, 0x86]);
    }

    #[test]
    fn costs_take_nav2_published_values_then_rviz_costmap_colours_cell_for_cell() {
        // `cost_translation_table_` of `costmap_2d_publisher.cpp`, with -1
        // as the byte 255.
        let table: [u8; 256] = std::array::from_fn(|i| match i {
            0 => 0,
            1..253 => (1 + (97 * (i - 1)) / 251) as u8,
            253 => 99,
            254 => 100,
            _ => (-1_i8).cast_unsigned(),
        });
        let palette = rviz_costmap_palette();
        for cost in 0..=u8::MAX {
            assert_eq!(
                published_cost(cost),
                table[usize::from(cost)],
                "cost {cost}"
            );
            assert_eq!(
                costmap_palette(cost),
                shown(palette[usize::from(cost)]),
                "palette value {cost}"
            );
            assert_eq!(
                cost_colour(cost),
                shown(palette[usize::from(table[usize::from(cost)])]),
                "cost {cost}"
            );
        }
        assert_eq!(cost_colour(0), [255, 255, 255], "free is white");
        assert_eq!(cost_colour(128), [127, 0, 128]);
        assert_eq!(cost_colour(253), [0, 255, 255], "inscribed is cyan");
        assert_eq!(cost_colour(254), [255, 0, 255], "lethal is purple");
        assert_eq!(cost_colour(255), [0x70, 0x89, 0x86]);
    }

    #[test]
    fn each_mapping_draws_its_grid_as_a_png_with_the_highest_row_on_top() {
        // Row 0 is the lowest y.
        let cells = [0, 100, 255, 50, 101, 128];
        for mapping in ["occupancy", "costs"] {
            let colour = match mapping {
                "occupancy" => occupancy_colour,
                _ => cost_colour,
            };
            let content = apply_content_policies(
                grid_policies(mapping, None, None).content(),
                grid_message(&cells, 3, 2, 0.05),
            )
            .expect("draws");
            assert_eq!(
                document(&content),
                json!({ "columns": 3, "rows": 2, "cell_size_m": 0.05 }),
                "{mapping}: the document leaves the cells out"
            );
            let picture = decoded_rgb(&content);
            assert_eq!((picture.width(), picture.height()), (3, 2));
            for (x, y, pixel) in picture.enumerate_pixels() {
                let source_row = 1 - y;
                assert_eq!(
                    pixel.0,
                    colour(cells[(source_row * 3 + x) as usize]),
                    "{mapping}: pixel ({x}, {y})"
                );
            }
        }
    }

    #[test]
    fn a_grid_of_no_cells_is_the_document_alone() {
        for (columns, rows) in [(0, 0), (0, 4), (4, 0)] {
            let content = apply_content_policies(
                grid_policies("occupancy", Some(4096), Some("downscale")).content(),
                grid_message(&[], columns, rows, 0.05),
            )
            .expect("an empty grid is answered");
            assert_eq!(
                content.blob, None,
                "{columns} x {rows}: no cells, no picture"
            );
            assert_eq!(
                document(&content),
                json!({ "columns": columns, "rows": rows, "cell_size_m": 0.05 })
            );
        }
        let content = apply_response_policies(
            grid_policies("costs", Some(4096), Some("downscale")).content(),
            json!({ "cells": "", "columns": 0, "rows": 0, "cell_size_m": 0.05, "message": "no map yet" }),
        )
        .expect("an empty answer is answered");
        assert_eq!(content.blob, None);
    }

    #[test]
    fn a_grid_its_cells_do_not_fill_or_without_a_cell_size_is_refused() {
        let policies = grid_policies("occupancy", None, None);
        let error = apply_content_policies(policies.content(), grid_message(&[0; 5], 3, 2, 0.05))
            .expect_err("5 cells do not fill 3 x 2");
        assert_eq!(
            error,
            PublishError::BadFrame {
                detail: "5 bytes do not match 3x2 grid (6 expected)".to_string()
            }
        );
        let mut unsized_grid = grid_message(&[0; 6], 3, 2, 0.05);
        unsized_grid["cell_size_m"] = json!("0.05");
        let error = apply_content_policies(policies.content(), unsized_grid)
            .expect_err("a cell size is a number");
        assert_eq!(
            error,
            PublishError::Field {
                role: "cell_size",
                name: "cell_size_m".to_string(),
                problem: "is not a number".to_string(),
            }
        );
    }

    #[test]
    fn a_halved_block_keeps_its_highest_ranked_cell() {
        let occupancy = |block: &[u8]| kept_cell(GridMapping::Occupancy, block.iter().copied());
        assert_eq!(occupancy(&[0, 255, 100, 0]), 100, "occupied beside unknown");
        assert_eq!(occupancy(&[65, 255]), 65, "the threshold is occupied");
        assert_eq!(
            occupancy(&[64, 255, 0]),
            255,
            "unknown above the unoccupied"
        );
        assert_eq!(occupancy(&[0, 101, 200, 50]), 200, "101 to 254 are unknown");
        assert_eq!(occupancy(&[64, 30, 0, 12]), 64);
        assert_eq!(occupancy(&[65, 100, 99]), 100);
        let costs = |block: &[u8]| kept_cell(GridMapping::Costs, block.iter().copied());
        assert_eq!(costs(&[254, 255, 0, 0]), 255, "unknown wins over lethal");
        assert_eq!(costs(&[254, 253, 0, 1]), 254);
        assert_eq!(costs(&[7]), 7, "a corner block of one cell");
    }

    /// The content of the snapshot of the grid `message` once it is the
    /// smaller `grid`: the picture of `grid` and the document of `message`
    /// with the counts and the cell size of `grid`.
    fn grid_content(grid: &Grid, message: &Value) -> SnapshotContent {
        let mut document = message.clone();
        remove_field(&mut document, "cells");
        set_field(&mut document, "columns", json!(grid.columns));
        set_field(&mut document, "rows", json!(grid.rows));
        set_field(&mut document, "cell_size_m", json!(grid.cell_size));
        SnapshotContent::new(
            &document,
            Some(Blob {
                codec: ImageCodec::Png,
                base64: grid.picture().expect("draws"),
            }),
        )
    }

    /// An occupancy grid of `size` x `size` cells of free values in a
    /// pattern PNG cannot compress well, an unknown column at the second
    /// highest x, and a one-cell wall at the highest x.
    fn walled_grid(size: u32) -> Vec<u8> {
        Vec::from_fn((size * size) as usize, |index| {
            let (x, y) = (index as u32 % size, index as u32 / size);
            match size - 1 - x {
                0 => 100,
                1 => 255,
                _ => ((x * 31 + y * 17) % u32::from(OCCUPIED_THRESHOLD)) as u8,
            }
        })
    }

    #[test]
    fn a_one_cell_wall_at_an_odd_edge_survives_two_halvings() {
        let cell_size = f64::from(0.05_f32);
        let message = grid_message(&walled_grid(67), 67, 67, cell_size);
        let source = Grid {
            mapping: GridMapping::Occupancy,
            cells: walled_grid(67),
            columns: 67,
            rows: 67,
            cell_size,
        };
        let once = grid_content(&source.halved(), &message);
        let twice = grid_content(&source.halved().halved(), &message);
        assert!(
            once.size() > twice.size(),
            "one halving is over the limit of two"
        );
        let content = apply_content_policies(
            grid_policies("occupancy", Some(twice.size()), Some("downscale")).content(),
            message,
        )
        .expect("two halvings fit");
        assert_eq!(content, twice);
        assert_eq!(
            document(&content),
            json!({ "columns": 17, "rows": 17, "cell_size_m": cell_size * 4.0 }),
            "the counts round up and the cell size doubles at each halving"
        );
        let picture = decoded_rgb(&content);
        for y in 0..17 {
            assert_eq!(picture.get_pixel(16, y).0, [0, 0, 0], "the wall at row {y}");
        }
    }

    #[test]
    fn a_halving_of_an_odd_count_places_the_last_source_cell_in_the_top_row_and_last_column() {
        let mut cells = vec![0; 33 * 33];
        cells[32 * 33 + 32] = 100;
        cells[32] = 255;
        let message = grid_message(&cells, 33, 33, 0.05);
        let full = apply_content_policies(
            grid_policies("occupancy", None, None).content(),
            message.clone(),
        )
        .expect("draws");
        let content = apply_content_policies(
            grid_policies("occupancy", Some(full.size() - 1), Some("downscale")).content(),
            message,
        )
        .expect("one halving fits");
        assert_eq!(
            document(&content),
            json!({ "columns": 17, "rows": 17, "cell_size_m": 0.1 })
        );
        let picture = decoded_rgb(&content);
        assert_eq!(
            picture.get_pixel(16, 0).0,
            [0, 0, 0],
            "the cell at the highest x and y is the top right pixel"
        );
        assert_eq!(
            picture.get_pixel(16, 16).0,
            [0x70, 0x89, 0x86],
            "the cell at the highest x and the lowest y is the bottom right pixel"
        );
        let free = picture.pixels().filter(|pixel| pixel.0 == [255; 3]).count();
        assert_eq!(free, 17 * 17 - 2);
    }

    #[test]
    fn a_halving_keeps_the_extent_of_the_grid() {
        let extent = json!([-1.0, 0.65, -0.5, 1.15]);
        let message = json!({
            "cells": BASE64.encode(vec![0; 33 * 33]),
            "columns": 33,
            "rows": 33,
            "cell_size_m": 0.05,
            "extent": extent,
        });
        let full = apply_content_policies(
            grid_policies("occupancy", None, None).content(),
            message.clone(),
        )
        .expect("draws");
        let content = apply_content_policies(
            grid_policies("occupancy", Some(full.size() - 1), Some("downscale")).content(),
            message,
        )
        .expect("one halving fits");
        assert_eq!(
            document(&content),
            json!({ "columns": 17, "rows": 17, "cell_size_m": 0.1, "extent": extent })
        );
    }

    #[test]
    fn a_grid_halves_while_its_halved_edges_reach_the_minimum_and_then_rejects() {
        let cells = walled_grid(31);
        let message = grid_message(&cells, 31, 31, 0.05);
        let source = Grid {
            mapping: GridMapping::Occupancy,
            cells,
            columns: 31,
            rows: 31,
            cell_size: 0.05,
        };
        let halved = grid_content(&source.halved(), &message);
        let content = apply_content_policies(
            grid_policies("occupancy", Some(halved.size()), Some("downscale")).content(),
            message.clone(),
        )
        .expect("31 halves to 16, the minimum edge");
        assert_eq!(content, halved);
        let error = apply_content_policies(
            grid_policies("occupancy", Some(halved.size() - 1), Some("downscale")).content(),
            message,
        )
        .expect_err("16 does not halve");
        assert_eq!(
            error,
            PublishError::Oversize {
                size: halved.size(),
                limit: halved.size() - 1
            }
        );
    }
}
