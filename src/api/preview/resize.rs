use std::io::Cursor;
use std::sync::Arc;

use bytes::Bytes;
use image::{
    DynamicImage, ImageDecoder, Limits,
    codecs::jpeg::{JpegDecoder, JpegEncoder},
    imageops::FilterType,
    metadata::Orientation,
};
use serde::{Deserialize, Deserializer};
use tokio::sync::Semaphore;

use super::Frame;
use crate::api::encoding::SnapshotSizes;
use crate::reolink::wire::LiveStream;

const MAX_EDGE: u32 = 8192;
const MAX_OUTPUT_PIXELS: u64 = 32 * 1024 * 1024;

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Resize {
    #[serde(default, deserialize_with = "dimension")]
    width: Option<u32>,
    #[serde(default, deserialize_with = "dimension")]
    height: Option<u32>,
    #[serde(default, deserialize_with = "present")]
    scale: Option<f64>,
    #[serde(default = "keep_aspect")]
    keep_aspect_ratio: bool,
}

fn present<'de, T: Deserialize<'de>, D: Deserializer<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

fn dimension<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u32>, D::Error> {
    let value = f64::deserialize(d)?;
    if value.fract() == 0.0 && (1.0..=f64::from(MAX_EDGE)).contains(&value) {
        Ok(Some(value as u32))
    } else {
        Err(serde::de::Error::custom("invalid pixel dimension"))
    }
}

fn keep_aspect() -> bool {
    true
}

pub(super) enum ResizeError {
    InvalidSize,
    Image,
}

fn jpeg_decoder(jpeg: &Bytes) -> image::ImageResult<JpegDecoder<Cursor<&[u8]>>> {
    let mut decoder = JpegDecoder::new(Cursor::new(jpeg.as_ref()))?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_EDGE);
    limits.max_image_height = Some(MAX_EDGE);
    limits.max_alloc = Some(256 * 1024 * 1024);
    decoder.set_limits(limits)?;
    Ok(decoder)
}

impl Resize {
    pub(super) fn parse(raw: &str) -> Option<Self> {
        let size: Self = serde_json::from_str(raw).ok()?;
        let has_dimensions = size.width.is_some() || size.height.is_some();
        (has_dimensions != size.scale.is_some()
            && size.scale.is_none_or(|v| v.is_finite() && v > 0.0))
        .then_some(size)
    }

    fn dimensions(self, (width, height): (u32, u32)) -> Option<(u32, u32)> {
        let (w, h) = if self.scale.is_some() || self.keep_aspect_ratio {
            let factor = self.scale.unwrap_or_else(|| {
                let x = self
                    .width
                    .map_or(f64::INFINITY, |v| f64::from(v) / f64::from(width));
                let y = self
                    .height
                    .map_or(f64::INFINITY, |v| f64::from(v) / f64::from(height));
                x.min(y)
            });
            let scaled = |v| (f64::from(v) * factor).round().max(1.0) as u32;
            (scaled(width), scaled(height))
        } else {
            (self.width.unwrap_or(width), self.height.unwrap_or(height))
        };
        (w <= MAX_EDGE && h <= MAX_EDGE && u64::from(w) * u64::from(h) <= MAX_OUTPUT_PIXELS)
            .then_some((w, h))
    }

    pub(super) fn stream(self, sizes: SnapshotSizes) -> Option<LiveStream> {
        let (width, height) = self.dimensions(sizes.main)?;
        let sub_fits = sizes.sub.is_some_and(|(w, h)| {
            w >= width
                && h >= height
                && (w < sizes.main.0 || h < sizes.main.1)
                && u64::from(w) * u64::from(sizes.main.1) == u64::from(h) * u64::from(sizes.main.0)
        });
        Some(if sub_fits {
            LiveStream::Sub
        } else {
            LiveStream::Main
        })
    }

    pub(super) async fn apply(
        self,
        frame: Frame,
        main: Option<(u32, u32)>,
        slots: &Arc<Semaphore>,
    ) -> Result<Frame, ResizeError> {
        let (native, orientation) = {
            let mut decoder = jpeg_decoder(&frame.jpeg).map_err(|_| ResizeError::Image)?;
            let orientation = decoder.orientation().map_err(|_| ResizeError::Image)?;
            (decoder.dimensions(), orientation)
        };
        let oriented = |(w, h)| match orientation {
            Orientation::Rotate90
            | Orientation::Rotate270
            | Orientation::Rotate90FlipH
            | Orientation::Rotate270FlipH => (h, w),
            _ => (w, h),
        };
        let target = self
            .dimensions(oriented(main.unwrap_or(native)))
            .ok_or(ResizeError::InvalidSize)?;
        if orientation == Orientation::NoTransforms && target == native {
            return Ok(frame);
        }
        let permit = slots
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| ResizeError::Image)?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut image = DynamicImage::from_decoder(jpeg_decoder(&frame.jpeg).ok()?).ok()?;
            image.apply_orientation(orientation);
            let output = image.resize_exact(target.0, target.1, FilterType::Triangle);
            let mut bytes = Vec::new();
            JpegEncoder::new_with_quality(&mut bytes, 80)
                .encode_image(&output)
                .ok()?;
            Some(Frame::from_jpeg(bytes, frame.captured_at))
        })
        .await
        .ok()
        .flatten()
        .ok_or(ResizeError::Image)
    }
}
