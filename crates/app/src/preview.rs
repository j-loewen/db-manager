//! What a file in a BLOB looks like: pictures and text.

use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, imageops::FilterType};
use std::io::Cursor;

/// Pixels to each side that are kept; the window shows no more.
const MAX_SIDE: u32 = 2000;
const MAX_TEXT: usize = 1 << 20;

pub struct Picture {
    /// RGBA, maybe smaller than the picture is.
    pub pixels: Vec<u8>,
    pub shown: (u32, u32),
    pub size: (u32, u32),
    pub format: &'static str,
}

/// The kind of picture that these bytes begin with.
pub fn picture_format(bytes: &[u8]) -> Option<ImageFormat> {
    image::guess_format(bytes).ok().filter(ImageFormat::reading_enabled)
}

fn name(format: ImageFormat) -> &'static str {
    match format {
        ImageFormat::Jpeg => "JPEG",
        ImageFormat::Png => "PNG",
        ImageFormat::Gif => "GIF",
        ImageFormat::Bmp => "BMP",
        ImageFormat::WebP => "WebP",
        ImageFormat::Tiff => "TIFF",
        ImageFormat::Ico => "Icon",
        _ => "Picture",
    }
}

/// Takes a while for a large picture. The limits are for broken files, and
/// for those made to fill the memory.
pub fn picture(bytes: &[u8], format: ImageFormat) -> image::ImageResult<Picture> {
    let mut limits = Limits::default();
    limits.max_image_width = Some(30_000);
    limits.max_image_height = Some(30_000);
    limits.max_alloc = Some(512 << 20);
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(limits);
    let mut decoder = reader.into_decoder()?;
    // Cameras write a picture as it was held, and how to turn it.
    let turn = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut picture = DynamicImage::from_decoder(decoder)?;
    picture.apply_orientation(turn);
    let size = (picture.width(), picture.height());
    if size.0.max(size.1) > MAX_SIDE {
        picture = picture.resize(MAX_SIDE, MAX_SIDE, FilterType::Triangle);
    }
    let shown = (picture.width(), picture.height());
    Ok(Picture { pixels: picture.into_rgba8().into_raw(), shown, size, format: name(format) })
}

/// The text, if these bytes are some, and whether it is only the start.
pub fn text(bytes: &[u8]) -> Option<(String, bool)> {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    let part = &bytes[..bytes.len().min(MAX_TEXT)];
    let text = match std::str::from_utf8(part) {
        Ok(t) => t,
        // Cut within a character.
        Err(e) if part.len() < bytes.len() && e.error_len().is_none() => {
            std::str::from_utf8(&part[..e.valid_up_to()]).ok()?
        }
        Err(_) => return None,
    };
    let control = |c: char| c.is_control() && !matches!(c, '\n' | '\r' | '\t' | '\u{c}');
    // A few bytes are text by chance.
    if text.len() < 4 || text.contains(control) {
        return None;
    }
    Some((text.to_string(), part.len() < bytes.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encoded(w: u32, h: u32, format: ImageFormat) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        let picture = image::RgbImage::from_pixel(w, h, image::Rgb([200, 30, 30]));
        let picture = DynamicImage::from(picture);
        // Icons hold no other kind.
        let picture = if format == ImageFormat::Ico { picture.into_rgba8().into() } else { picture };
        picture.write_to(&mut out, format).unwrap();
        out.into_inner()
    }

    #[test]
    fn pictures() {
        use ImageFormat::*;
        for format in [Jpeg, Png, Gif, Bmp, WebP, Tiff, Ico] {
            let bytes = encoded(40, 20, format);
            assert_eq!(picture_format(&bytes), Some(format));
            let p = picture(&bytes, format).unwrap();
            assert_eq!((p.size, p.shown, p.pixels.len()), ((40, 20), (40, 20), 40 * 20 * 4), "{format:?}");
            assert!(p.pixels[0] > 180 && p.pixels[1] < 60 && p.pixels[3] == 255, "{format:?}");
            // Broken files are an error and nothing worse.
            let _ = picture(&bytes[..bytes.len() / 2], format);
        }
        let large = picture(&encoded(3000, 600, Png), Png).unwrap();
        assert_eq!((large.size, large.shown), ((3000, 600), (2000, 400)));
        // Says that it is 60000 pixels wide.
        let mut huge = encoded(4, 4, Bmp);
        huge[18..22].copy_from_slice(&60_000u32.to_le_bytes());
        assert!(picture(&huge, Bmp).is_err());
        assert_eq!(picture_format(b"%PDF-1.7"), None);
    }

    #[test]
    fn texts() {
        assert_eq!(text(b"\xEF\xBB\xBF<a>\xC3\xA4</a>\r\n"), Some(("<a>ä</a>\r\n".into(), false)));
        assert_eq!(text(b"abc\0def"), None);
        assert_eq!(text(b"\xFF\xD8\xFF\xE0abcd"), None);
        assert_eq!(text(b"ab"), None);
        let long = "ä".repeat(MAX_TEXT);
        let (start, cut) = text(format!("a{long}").as_bytes()).unwrap();
        assert!(cut && start.len() == MAX_TEXT - 1);
    }
}
