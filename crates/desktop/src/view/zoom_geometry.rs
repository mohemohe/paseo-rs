//! Web ZoomableImage geometry, in viewport points relative to the centered fit.
pub(crate) const MAX: f32 = 8.0;
pub(crate) const IN: f32 = 1.25;
pub(crate) const OUT: f32 = 0.8;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Transform {
    pub scale: f32,
    pub offset: [f32; 2],
}

pub(crate) const FIT: Transform = Transform {
    scale: 1.0,
    offset: [0.0; 2],
};

#[derive(Clone, Copy)]
pub(crate) struct Viewport {
    size: [f32; 2],
    fitted: [f32; 2],
}

impl Viewport {
    pub fn new(size: [f32; 2], image: [u32; 2]) -> Self {
        let [w, h] = image.map(f64::from);
        let width = (f64::from(size[0]) - 32.0).clamp(0.0, 960.0);
        let height = (f64::from(size[1]) - 32.0).clamp(0.0, 640.0);
        let scale = (width / w).min(height / h);
        Self {
            size,
            fitted: [
                (w * scale).min(width) as f32,
                (h * scale).min(height) as f32,
            ],
        }
    }

    pub fn center(self) -> [f32; 2] {
        self.size.map(|n| n / 2.0)
    }

    fn bounds(self, scale: f32) -> [f32; 2] {
        std::array::from_fn(|i| ((self.fitted[i] * scale - self.size[i]) / 2.0).max(0.0))
    }

    pub fn can_pan(self, t: Transform) -> bool {
        self.bounds(t.scale) != [0.0; 2]
    }

    pub fn pan(self, t: Transform, delta: [f32; 2]) -> Transform {
        let bounds = self.bounds(t.scale);
        Transform {
            offset: std::array::from_fn(|i| (t.offset[i] + delta[i]).clamp(-bounds[i], bounds[i])),
            ..t
        }
    }

    pub fn zoom(self, t: Transform, factor: f32, point: [f32; 2]) -> Transform {
        let scale = (t.scale * factor).clamp(FIT.scale, MAX);
        let center = self.center();
        let delta =
            std::array::from_fn(|i| (point[i] - center[i] - t.offset[i]) * (1.0 - scale / t.scale));
        self.pan(Transform { scale, ..t }, delta)
    }

    pub fn rect(self, t: Transform) -> [f32; 4] {
        let [w, h] = self.fitted.map(|n| n * t.scale);
        let [x, y] = self.center();
        [x + t.offset[0] - w / 2.0, y + t.offset[1] - h / 2.0, w, h]
    }

    pub fn contains(self, t: Transform, point: [f32; 2]) -> bool {
        let [x, y, w, h] = self.rect(t);
        (x..=x + w).contains(&point[0]) && (y..=y + h).contains(&point[1])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const VIEW: Viewport = Viewport {
        size: [800., 600.],
        fitted: [800., 400.],
    };

    #[test]
    fn aspect_fit_with_lightbox_padding_and_caps() {
        assert_eq!(Viewport::new([832., 632.], [1600, 800]).fitted, VIEW.fitted);
        assert_eq!(Viewport::new([832., 632.], [400, 800]).fitted, [300., 600.]);
        let large = Viewport::new([1600., 1200.], [1600, 800]);
        assert_eq!(large.fitted, [960., 480.]);
        assert!(!large.can_pan(Transform { scale: IN, ..FIT }));
        assert_eq!(Viewport::new(large.size, [400, 800]).fitted, [320., 640.]);
    }

    #[test]
    fn transformed_backdrop() {
        assert!(VIEW.contains(FIT, [400., 300.]));
        assert!(!VIEW.contains(FIT, [400., 50.]));
        assert!(VIEW.contains(Transform { scale: 2., ..FIT }, [10., 10.]));
    }

    #[test]
    fn focal_zoom_and_scale_limits() {
        let t = VIEW.zoom(FIT, 2., [600., 300.]);
        assert_eq!(t.offset, [-200., 0.]);
        assert_eq!(VIEW.zoom(t, 0.25, [600., 300.]), FIT);
        assert_eq!(VIEW.zoom(t, 10., VIEW.center()).scale, 8.);
    }

    #[test]
    fn pan_only_on_overflowing_axes() {
        assert!(!VIEW.can_pan(FIT));
        let t = VIEW.zoom(FIT, IN, VIEW.center());
        assert!(VIEW.can_pan(t));
        assert_eq!(VIEW.pan(t, [900., -900.]).offset, [100., 0.]);
        let tall = Viewport {
            fitted: [400., 500.],
            ..VIEW
        };
        assert!(tall.can_pan(t));
        assert_eq!(
            VIEW.pan(Transform { scale: 2., ..FIT }, [900., -900.])
                .offset,
            [400., -100.]
        );
    }
}
