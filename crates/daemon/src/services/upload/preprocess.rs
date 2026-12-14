//! Provider limits from Paseo v0.20.3 agent/preprocess-image.ts.
//! Both byte budgets measure base64, including padding.
use super::{ImageAttachment, base64_decode_lenient, base64_encode, sniff_raster_mime_type};
use image::{
    DynamicImage, ImageDecoder, ImageFormat, ImageReader, codecs::jpeg::JpegEncoder,
    imageops::FilterType,
};
use std::io::Cursor;

const MAX_SIDE: u32 = 2000;
const MAX_BYTES: usize = 9 * 1024 * 1024 / 2;
const MAX_PIXELS: u64 = 50_000_000;
const MAX_SOURCE: usize = 64 * 1024 * 1024;
pub(super) const MAX_IMAGES: usize = 100;

pub(super) fn process(mut input: ImageAttachment) -> Result<ImageAttachment, String> {
    if input.data.len() > MAX_SOURCE {
        return Err("Image attachment exceeds the 64 MiB encoded source ceiling".into());
    }
    let bytes = base64_decode_lenient(&input.data);
    if let Some(mime) = sniff_raster_mime_type(&bytes) {
        input.mime_type = mime.into();
    }
    let over = input.data.len() > MAX_BYTES;
    let reader = ImageReader::new(Cursor::new(&bytes))
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    let format = reader.format();
    let mime = input
        .mime_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let wide = matches!(format, Some(ImageFormat::Bmp | ImageFormat::Tiff))
        || (format.is_none() && matches!(mime.as_str(), "image/bmp" | "image/tiff"));
    let passthrough = (!wide && matches!(mime.as_str(), "image/gif" | "image/svg+xml"))
        || (format == Some(ImageFormat::WebP)
            && bytes.get(12..16) == Some(b"VP8X")
            && bytes.get(20).is_some_and(|flags| flags & 2 != 0));
    // A truncated container can still declare an oversized canvas. Do not let
    // decoder initialization failures bypass the limits for these headers.
    let declared = match format {
        Some(ImageFormat::Png) if bytes.len() >= 24 => Some((
            u32::from_be_bytes(bytes[16..20].try_into().unwrap()),
            u32::from_be_bytes(bytes[20..24].try_into().unwrap()),
        )),
        Some(ImageFormat::Gif) if bytes.len() >= 10 => Some((
            u32::from(u16::from_le_bytes([bytes[6], bytes[7]])),
            u32::from(u16::from_le_bytes([bytes[8], bytes[9]])),
        )),
        _ => None,
    };
    let mut decoder = match reader.into_decoder() {
        Ok(decoder) => decoder,
        Err(e) if wide => return Err(format!("Cannot transcode {mime} image attachment: {e}")),
        Err(_) if !over && declared.is_none_or(|(w, h)| w.max(h) <= MAX_SIDE) => return Ok(input),
        Err(e) => return Err(format!("Cannot resize over-budget image: {e}")),
    };
    let (w, h) = decoder.dimensions();
    if u64::from(w) * u64::from(h) > MAX_PIXELS {
        return Err(format!("Image {w}x{h} exceeds the 50 MP decode ceiling"));
    }
    if !wide && !over && w.max(h) <= MAX_SIDE {
        return Ok(input);
    }
    if passthrough {
        return Err("Animated or vector image exceeds provider limits".into());
    }
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut decoded = DynamicImage::from_decoder(decoder)
        .map_err(|e| format!("Cannot decode {w}x{h} image: {e}"))?;
    decoded.apply_orientation(orientation);
    clamp(decoded, MAX_BYTES).map_err(|e| e.to_string())
}

fn clamp(mut img: DynamicImage, budget: usize) -> image::ImageResult<ImageAttachment> {
    let scale = (f64::from(MAX_SIDE) / f64::from(img.width().max(img.height()))).min(1.);
    let fit = |side: u32| ((f64::from(side) * scale).round() as u32).max(1);
    let (mut w, mut h) = (fit(img.width()), fit(img.height()));
    let fits = |bytes: &[u8]| bytes.len().div_ceil(3) * 4 <= budget;
    let encoded = |bytes: &[u8], mime: &str| ImageAttachment {
        data: base64_encode(bytes),
        mime_type: mime.into(),
    };
    let mut smallest = Vec::new();
    loop {
        if (w, h) != (img.width(), img.height()) {
            img = img.resize_exact(w, h, FilterType::Lanczos3);
        }
        let mut bytes = Vec::new();
        img.write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)?;
        if fits(&bytes) {
            return Ok(encoded(&bytes, "image/png"));
        }
        let rgb = img.to_rgb8();
        for quality in [80, 70, 55, 40] {
            bytes.clear();
            JpegEncoder::new_with_quality(&mut bytes, quality).encode_image(&rgb)?;
            if fits(&bytes) {
                return Ok(encoded(&bytes, "image/jpeg"));
            }
        }
        if smallest.is_empty() || bytes.len() < smallest.len() {
            smallest = bytes;
        }
        w = w * 3 / 4;
        h = h * 3 / 4;
        if w.min(h) < 320 {
            return Ok(encoded(&smallest, "image/jpeg"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample(format: ImageFormat, width: u32) -> ImageAttachment {
        let mut bytes = Cursor::new(Vec::new());
        DynamicImage::new_rgb8(width, 16)
            .write_to(&mut bytes, format)
            .unwrap();
        ImageAttachment {
            data: base64_encode(bytes.get_ref()),
            mime_type: format.to_mime_type().into(),
        }
    }
    #[test]
    fn large_png_is_scaled() {
        let out = process(sample(ImageFormat::Png, 4000)).unwrap();
        assert!(out.data.len() <= MAX_BYTES);
        let img = image::load_from_memory(&base64_decode_lenient(&out.data)).unwrap();
        assert_eq!((img.width(), img.height()), (2000, 8));
    }
    #[test]
    fn small_png_and_gif_are_unchanged() {
        for format in [ImageFormat::Png, ImageFormat::Gif] {
            let input = sample(format, 32);
            assert_eq!(process(input.clone()).unwrap(), input);
        }
        assert!(process(sample(ImageFormat::Gif, 2001)).is_err());
    }
    #[test]
    fn oversized_header_cannot_bypass_limits_on_decode_failure() {
        let mut image = sample(ImageFormat::Png, 4000);
        image.data = base64_encode(&base64_decode_lenient(&image.data)[..24]);
        assert!(process(image).is_err());
    }

    #[test]
    fn jpeg_fallback_fits_a_tighter_base64_budget() {
        let mut img = image::RgbImage::new(128, 128);
        let mut seed = 1u32;
        for byte in img.as_mut() {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            *byte = (seed >> 24) as u8;
        }
        let output = clamp(DynamicImage::ImageRgb8(img), 20_000).unwrap();
        assert_eq!(output.mime_type, "image/jpeg");
        assert!(output.data.len() <= 20_000);
    }

    #[test]
    fn truncated_bmp_and_tiff_require_transcoding() {
        for format in [ImageFormat::Bmp, ImageFormat::Tiff] {
            let mut input = sample(format, 16);
            input.data = base64_encode(&base64_decode_lenient(&input.data)[..8]);
            assert!(process(input).unwrap_err().contains("Cannot transcode"));
        }
    }
    #[test]
    fn unrecognized_bmp_and_tiff_headers_are_rejected() {
        for (mime, header) in [("image/tiff", b"I"), ("image/bmp", b"B")] {
            let input = ImageAttachment {
                data: base64_encode(header),
                mime_type: format!(" {} ; name=test", mime.to_ascii_uppercase()),
            };
            let error = process(input).unwrap_err();
            assert!(error.starts_with(&format!("Cannot transcode {mime} image attachment")));
        }
    }

    #[test]
    fn bmp_and_tiff_become_png() {
        for format in [ImageFormat::Bmp, ImageFormat::Tiff] {
            let out = process(sample(format, 32)).unwrap();
            assert_eq!(out.mime_type, "image/png");
            assert_eq!(
                image::guess_format(&base64_decode_lenient(&out.data)).unwrap(),
                ImageFormat::Png
            );
        }
    }
}
