use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Qoi,
    Png,
}

impl Format {
    pub fn parse(req: &Value) -> Result<Self> {
        let name = match &req["format"] {
            Value::Null => return Ok(Self::Qoi),
            Value::String(name) => name.as_str(),
            other => bail!("\"format\" is {other}, not a name"),
        };
        [Self::Qoi, Self::Png].into_iter().find(|f| f.name() == name).ok_or_else(|| anyhow!("unknown format {name:?}"))
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Qoi => "qoi",
            Self::Png => "png",
        }
    }

    pub fn encode(self, rgb: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
        match self {
            Self::Qoi => qoi::encode_to_vec(rgb, width, height).context("qoi"),
            Self::Png => encode_png(rgb, width, height).context("png"),
        }
    }
}

fn encode_png(rgb: &[u8], width: u32, height: u32) -> Result<Vec<u8>, png::EncodingError> {
    let mut out = vec![];
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(rgb)?;
    writer.finish()?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const WIDTH: u32 = 3;
    const HEIGHT: u32 = 2;
    const RGB: [u8; 18] = [255, 0, 0, 0, 255, 0, 0, 0, 255, 1, 2, 3, 250, 251, 252, 0, 0, 0];

    #[test]
    fn a_png_is_8_bit_rgb_and_keeps_every_pixel() {
        let encoded = Format::Png.encode(&RGB, WIDTH, HEIGHT).unwrap();
        let mut reader = png::Decoder::new(std::io::Cursor::new(encoded)).read_info().unwrap();
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut pixels).unwrap();
        assert_eq!((info.width, info.height, info.color_type, info.bit_depth), (WIDTH, HEIGHT, png::ColorType::Rgb, png::BitDepth::Eight));
        assert_eq!(pixels, RGB);
    }

    #[test]
    fn a_qoi_keeps_every_pixel() {
        let (header, pixels) = qoi::decode_to_vec(Format::Qoi.encode(&RGB, WIDTH, HEIGHT).unwrap()).unwrap();
        assert_eq!((header.width, header.height), (WIDTH, HEIGHT));
        assert_eq!(pixels, RGB);
    }

    #[test]
    fn pixels_that_do_not_fill_the_image_are_an_error() {
        for format in [Format::Qoi, Format::Png] {
            assert!(format.encode(&RGB[..15], WIDTH, HEIGHT).is_err(), "{format:?}");
        }
    }

    #[test]
    fn a_format_is_qoi_unless_the_request_names_another() {
        for (req, format) in [
            (json!({}), Format::Qoi),
            (json!({"format": null}), Format::Qoi),
            (json!({"format": "qoi"}), Format::Qoi),
            (json!({"format": "png"}), Format::Png),
        ] {
            assert_eq!(Format::parse(&req).unwrap(), format, "{req}");
        }
        for wrong in [json!({"format": "jpeg"}), json!({"format": "PNG"}), json!({"format": ""}), json!({"format": 1}), json!({"format": ["png"]})] {
            assert!(Format::parse(&wrong).is_err(), "{wrong}");
        }
    }
}
