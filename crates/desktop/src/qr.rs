use qrcode::{Color, EcLevel, QrCode};
use rune::Pixels;
use std::cell::RefCell;

pub struct QrMatrix {
    pub width: usize,
    pub dark: Vec<bool>,
}

pub fn qr_modules(data: &str) -> Option<QrMatrix> {
    let code = QrCode::with_error_correction_level(data, EcLevel::M).ok()?;
    Some(QrMatrix {
        width: code.width(),
        dark: code
            .to_colors()
            .into_iter()
            .map(|c| c == Color::Dark)
            .collect(),
    })
}

fn rgba(matrix: &QrMatrix) -> (usize, Vec<u8>) {
    // 224 pt less the padding and border, at the desktop icon density (2x).
    let modules = matrix.width + 2;
    let scale = 396 / modules;
    let side = modules * scale;
    let mut bytes = vec![255; side * side * 4];
    for (i, dark) in matrix.dark.iter().enumerate() {
        if !dark {
            continue;
        }
        let x = (1 + i % matrix.width) * scale;
        let y = (1 + i / matrix.width) * scale;
        for row in y..y + scale {
            for col in x..x + scale {
                let offset = (row * side + col) * 4;
                bytes[offset..offset + 3].fill(0);
            }
        }
    }
    (side, bytes)
}

struct CachedQr {
    url: String,
    image: Option<(f32, Pixels)>,
}

#[derive(Default)]
pub(crate) struct PairingQr(RefCell<Option<CachedQr>>);

impl PairingQr {
    pub(crate) fn image(&self, url: Option<&str>) -> Option<(f32, Pixels)> {
        let mut cache = self.0.borrow_mut();
        let Some(url) = url else {
            *cache = None;
            return None;
        };
        if cache.as_ref().is_none_or(|old| old.url != url) {
            let image = qr_modules(url).map(|matrix| {
                let (side, bytes) = rgba(&matrix);
                (
                    side as f32 / 2.,
                    Pixels::from_rgba(side as u32, side as u32, bytes),
                )
            });
            *cache = Some(CachedQr {
                url: url.into(),
                image,
            });
        }
        cache.as_ref()?.image.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn version_two_and_quiet_zone() {
        let matrix = qr_modules("https://example.com").unwrap();
        assert_eq!(matrix.width, 17 + 4 * 2);
        let w = matrix.width;
        for i in [0, w - 1, w * (w - 1)] {
            assert!(matrix.dark[i]);
        }
        let (side, pixels) = rgba(&matrix);
        assert_eq!(pixels.len(), side * side * 4);
        let scale = side / (w + 2);
        for (i, pixel) in pixels.as_chunks::<4>().0.iter().enumerate() {
            let inside = scale..side - scale;
            if !inside.contains(&(i % side)) || !inside.contains(&(i / side)) {
                assert_eq!(pixel, &[255; 4]);
            }
        }
        let start = (scale * side + scale) * 4;
        assert_eq!(&pixels[start..start + 4], &[0, 0, 0, 255]);
    }
}
