use daemon_config::hardware::{CameraEncoding, VideoMode};
use linuxvideo::format::{PixFormat, PixelFormat};
use linuxvideo::{Device, Fract};
use std::fs::File;
use std::io::{self, BufWriter};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

/// The frames that a camera needs to set its exposure.
const FRAMES_TO_SKIP: usize = 9;
const PICTURE_TIMEOUT: Duration = Duration::from_secs(5);
const FRAME_POLL: Duration = Duration::from_millis(5);

pub(super) fn offers(node: &str, mode: &VideoMode) -> io::Result<bool> {
    let intervals = Device::open(node)?.frame_intervals(
        pixel_format(mode.camera_encoding),
        mode.resolution.width.get(),
        mode.resolution.height.get(),
    );
    match intervals {
        // A camera node drops the frames of a faster camera.
        Ok(intervals) => Ok(intervals.min() <= Fract::new(1, mode.frame_rate.get())),
        // The answer of a driver for a size or an encoding it does not have.
        Err(error) if error.kind() == io::ErrorKind::InvalidInput => Ok(false),
        Err(error) => Err(error),
    }
}

const fn pixel_format(encoding: CameraEncoding) -> PixelFormat {
    PixelFormat::from_fourcc(encoding.fourcc())
}

/// Saves a picture at `stem` with the extension of its format.
pub(super) fn take_picture(node: &str, stem: &Path) -> io::Result<PathBuf> {
    let capture = Device::open(node)?.video_capture(PixFormat::new(
        640,
        480,
        pixel_format(CameraEncoding::Yuyv),
    ))?;
    let format = capture.format();
    let [width, height, bytes_per_line] =
        [format.width(), format.height(), format.bytes_per_line()];
    let encoding = CameraEncoding::ALL
        .into_iter()
        .find(|encoding| pixel_format(*encoding) == format.pixel_format())
        .ok_or_else(|| {
            io::Error::other(format!(
                "it gives frames of the encoding {}, which this cannot read",
                format.pixel_format()
            ))
        })?;
    let frame = exposed_frame(capture)?;
    match encoding {
        CameraEncoding::Mjpeg => {
            let path = stem.with_extension("jpg");
            std::fs::write(&path, frame)?;
            Ok(path)
        }
        CameraEncoding::Yuyv => {
            let path = stem.with_extension("png");
            let picture = Yuyv {
                width,
                height,
                bytes_per_line,
                frame: &frame,
            };
            picture.write_png(BufWriter::new(File::create(&path)?))?;
            Ok(path)
        }
    }
}

fn exposed_frame(capture: linuxvideo::VideoCaptureDevice) -> io::Result<Vec<u8>> {
    let mut stream = capture.into_stream()?;
    let deadline = Instant::now() + PICTURE_TIMEOUT;
    let mut good_frames = 0;
    while Instant::now() < deadline {
        if stream.will_block()? {
            thread::sleep(FRAME_POLL);
            continue;
        }
        let frame = stream.dequeue(|frame| {
            let is_good = !frame.is_error() && !frame.is_empty();
            good_frames += usize::from(is_good);
            Ok((is_good && good_frames > FRAMES_TO_SKIP).then(|| frame.to_vec()))
        })?;
        if let Some(frame) = frame {
            return Ok(frame);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "it gave no picture in time",
    ))
}

struct Yuyv<'a> {
    width: u32,
    height: u32,
    bytes_per_line: u32,
    frame: &'a [u8],
}

impl Yuyv<'_> {
    fn write_png(&self, out: impl io::Write) -> io::Result<()> {
        let mut encoder = png::Encoder::new(out, self.width, self.height);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()?
            .write_image_data(&self.rgb()?)
            .map_err(io::Error::from)
    }

    fn rgb(&self) -> io::Result<Vec<u8>> {
        let [line, row, height] =
            [self.bytes_per_line, self.width * 2, self.height].map(|size| size as usize);
        if row == 0 || line < row || self.frame.len() < line * height {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "it gave an incomplete frame",
            ));
        }
        Ok(self
            .frame
            .chunks(line)
            .take(height)
            .flat_map(|line| line[..row].as_chunks::<4>().0)
            .flat_map(|&[left, blue, right, red]| [rgb(left, blue, red), rgb(right, blue, red)])
            .flatten()
            .collect())
    }
}

/// ITU-R BT.601 with video levels, in 8-bit fixed point.
fn rgb(luma: u8, blue: u8, red: u8) -> [u8; 3] {
    let luma = 298 * (i32::from(luma) - 16) + 128;
    let blue = i32::from(blue) - 128;
    let red = i32::from(red) - 128;
    [
        luma + 409 * red,
        luma - 100 * blue - 208 * red,
        luma + 516 * blue,
    ]
    .map(|level| u8::try_from((level >> 8).clamp(0, 255)).unwrap_or(u8::MAX))
}

#[cfg(test)]
mod tests {
    use super::Yuyv;

    #[test]
    fn a_yuyv_frame_becomes_rgb_without_the_padding_of_its_lines() {
        let picture = Yuyv {
            width: 2,
            height: 2,
            bytes_per_line: 6,
            frame: &[
                16, 128, 235, 128, 9, 9, // black and white
                81, 90, 81, 240, 9, 9, // red
            ],
        };

        assert_eq!(
            picture.rgb().unwrap(),
            [0, 0, 0, 255, 255, 255, 255, 0, 0, 255, 0, 0]
        );
        let mut png = Vec::new();
        picture.write_png(&mut png).unwrap();
        assert!(png.starts_with(b"\x89PNG"));
    }

    #[test]
    fn a_short_frame_is_refused() {
        let picture = Yuyv {
            width: 2,
            height: 2,
            bytes_per_line: 4,
            frame: &[16, 128, 235, 128],
        };

        assert!(
            picture
                .rgb()
                .unwrap_err()
                .to_string()
                .contains("incomplete")
        );
    }
}
