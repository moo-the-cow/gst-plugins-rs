// Copyright (C) 2025 Sebastian Dröge <sebastian@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

/**
 * SECTION:element-burn-yoloxinference
 * @see_also: objectdetectionoverlay, yoloxtensordec.
 *
 * [burn](https://burn.dev)-based inference element that performs
 * [YOLOX](https://github.com/Megvii-BaseDetection/YOLOX) object detection.
 *
 * |[
 * gst-launch-1.0 souphttpsrc location=https://raw.githubusercontent.com/tracel-ai/models/ab8c64bd7e1f45e99cc321ce900a5b5e6b97910c/yolox-burn/samples/dog_bike_man.jpg \
 *     ! jpegdec ! videoconvertscale ! "video/x-raw,width=800,height=640" \
 *     ! burn-yoloxinference ! yoloxtensordec label-file=COCO_classes.txt \
 *     ! videoconvertscale ! objectdetectionoverlay \
 *     ! videoconvertscale ! imagefreeze ! autovideosink -v
 * |] This takes a JPEG, performs object detection via `burn-yoloxinference` on it, decodes the
 * inferred tensors with `yoloxtensordec` and then overlays the detected objects on the frame via
 * `objectdetectionoverlay`.
 *
 * Since: plugins-rs-0.15.0
 */
use gst::{glib, subclass::prelude::*};
use gst_video::{prelude::*, subclass::prelude::*};

use byte_slice_cast::*;

use std::sync::{LazyLock, Mutex};

use super::yolox_burn::model::{weights, yolox};

use burn::{
    backend::NdArray,
    tensor::{backend::Backend, Device, Tensor, TensorData},
};

const YOLOX_OUT: &glib::GStr = glib::gstr!("yolox-out");

static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "burn-yoloxinference",
        gst::DebugColorFlags::empty(),
        Some("Burn YOLOX Inference Element"),
    )
});

struct VecWrapper<T>(Vec<T>);

impl<T: ToByteSlice> AsRef<[u8]> for VecWrapper<T> {
    fn as_ref(&self) -> &[u8] {
        self.0.as_byte_slice()
    }
}
impl<T: ToMutByteSlice> AsMut<[u8]> for VecWrapper<T> {
    fn as_mut(&mut self) -> &mut [u8] {
        self.0.as_mut_byte_slice()
    }
}

struct State {
    device: Device<NdArray>,
    model: yolox::Yolox<NdArray>,
    num_classes: u32,
    info: Option<gst_video::VideoInfo>,
}

#[derive(Default)]
pub struct YoloxInference {
    state: Mutex<Option<State>>,
}

#[glib::object_subclass]
impl ObjectSubclass for YoloxInference {
    const NAME: &'static str = "GstBurnYoloxInference";
    type Type = super::YoloxInference;
    type ParentType = gst_base::BaseTransform;
}

impl ObjectImpl for YoloxInference {}

impl GstObjectImpl for YoloxInference {}

impl ElementImpl for YoloxInference {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static ELEMENT_METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "Burn YOLOX Inference Element",
                "Inference/Classification/Video",
                "Runs inference on video frames via a YOLOX model",
                "Sebastian Dröge <sebastian@centricular.com>",
            )
        });

        Some(&*ELEMENT_METADATA)
    }

    fn pad_templates() -> &'static [gst::PadTemplate] {
        static PAD_TEMPLATES: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
            let sink_caps = gst_video::VideoCapsBuilder::new()
                .format(gst_video::VideoFormat::Rgb)
                .pixel_aspect_ratio(gst::Fraction::new(1, 1))
                .build();
            let sink_pad_template = gst::PadTemplate::new(
                "sink",
                gst::PadDirection::Sink,
                gst::PadPresence::Always,
                &sink_caps,
            )
            .unwrap();

            let src_caps = gst_video::VideoCapsBuilder::new()
                .format(gst_video::VideoFormat::Rgb)
                .pixel_aspect_ratio(gst::Fraction::new(1, 1))
                .field(
                    YOLOX_OUT,
                    gst::Array::new([gst::Caps::builder("tensor/strided")
                        .field(
                            "dims",
                            gst::Array::from_values([
                                0i32.to_send_value(),
                                gst::IntRange::<i32>::new(5, i32::MAX).to_send_value(),
                            ]),
                        )
                        .field("dims-order", "row-major")
                        .field("type", "float32")
                        .build()]),
                )
                .build();
            let src_pad_template = gst::PadTemplate::new(
                "src",
                gst::PadDirection::Src,
                gst::PadPresence::Always,
                &src_caps,
            )
            .unwrap();

            vec![sink_pad_template, src_pad_template]
        });

        PAD_TEMPLATES.as_ref()
    }
}

impl BaseTransformImpl for YoloxInference {
    const MODE: gst_base::subclass::BaseTransformMode =
        gst_base::subclass::BaseTransformMode::AlwaysInPlace;
    const PASSTHROUGH_ON_SAME_CAPS: bool = false;
    const TRANSFORM_IP_ON_PASSTHROUGH: bool = true;

    fn start(&self) -> Result<(), gst::ErrorMessage> {
        let mut state = self.state.lock().unwrap();

        // TODO: allow different backends/devices
        let device = Default::default();
        // TODO: Add properties for selecting different model sizes
        // or loading weights from a file
        let model: yolox::Yolox<NdArray> =
            match yolox::Yolox::yolox_tiny_pretrained(weights::YoloxTiny::Coco, &device) {
                Ok(model) => model,
                Err(err) => {
                    gst::error!(CAT, imp = self, "Failed to load pre-trained weights: {err}");
                    return Err(gst::error_msg!(
                        gst::ResourceError::OpenRead,
                        ["Failed to load pre-trained weights: {err}"]
                    ));
                }
            };

        *state = Some(State {
            device,
            model,
            num_classes: 80, // FIXME
            info: None,
        });

        gst::info!(CAT, imp = self, "Started");

        Ok(())
    }

    fn stop(&self) -> Result<(), gst::ErrorMessage> {
        *self.state.lock().unwrap() = None;
        gst::info!(CAT, imp = self, "Stopped");
        Ok(())
    }

    fn set_caps(&self, incaps: &gst::Caps, outcaps: &gst::Caps) -> Result<(), gst::LoggableError> {
        gst::debug!(CAT, imp = self, "Received caps {incaps:?}");

        let mut state_guard = self.state.lock().unwrap();
        let Some(state) = &mut *state_guard else {
            return Err(gst::loggable_error!(CAT, "Invalid state"));
        };

        let Ok(info) = gst_video::VideoInfo::from_caps(incaps) else {
            return Err(gst::loggable_error!(CAT, "Invalid caps {incaps:?}"));
        };
        state.info = Some(info);

        drop(state_guard);

        self.parent_set_caps(incaps, outcaps)
    }

    fn transform_caps(
        &self,
        direction: gst::PadDirection,
        caps: &gst::Caps,
        filter: Option<&gst::Caps>,
    ) -> Option<gst::Caps> {
        let res = if direction == gst::PadDirection::Src {
            let mut res = caps.copy();
            for s in res.get_mut().unwrap().iter_mut() {
                s.remove_field(YOLOX_OUT);
            }

            res
        } else {
            let state = self.state.lock().unwrap();

            let mut res = caps.copy();
            for s in res.get_mut().unwrap().iter_mut() {
                s.set(
                    YOLOX_OUT,
                    gst::Array::new([gst::Caps::builder("tensor/strided")
                        .field(
                            "dims",
                            gst::Array::new([
                                0i32.to_send_value(),
                                if let Some(state) = &*state {
                                    (5 + state.num_classes as i32).to_send_value()
                                } else {
                                    gst::IntRange::<i32>::new(5, i32::MAX).to_send_value()
                                },
                            ]),
                        )
                        .field("dims-order", "row-major")
                        .field("type", "float32")
                        .build()]),
                );
            }

            res
        };

        let res = filter
            .map(|filter| filter.intersect_with_mode(&res, gst::CapsIntersectMode::First))
            .unwrap_or(res);

        Some(res)
    }

    fn transform_ip(
        &self,
        buffer: &mut gst::BufferRef,
    ) -> Result<gst::FlowSuccess, gst::FlowError> {
        let state_guard = self.state.lock().unwrap();
        let Some(state) = &*state_guard else {
            gst::debug!(CAT, imp = self, "Wrong state");
            return Err(gst::FlowError::Flushing);
        };

        let Some(ref info) = state.info else {
            gst::error!(CAT, imp = self, "No caps");
            return Err(gst::FlowError::NotNegotiated);
        };

        let Ok(frame) = gst_video::VideoFrameRef::from_buffer_ref_writable(buffer, info) else {
            gst::error!(CAT, imp = self, "Failed to map video frame");
            return Err(gst::FlowError::Error);
        };

        let width = frame.width() as usize;
        let height = frame.height() as usize;
        let stride = frame.plane_stride()[0] as usize;

        // Copy to a Vec
        let mut out_data = vec![0u8; width * height * 3];
        let in_data = frame.plane_data(0).unwrap();
        for (out_line, in_line) in Iterator::zip(
            out_data.chunks_exact_mut(width * 3),
            in_data.chunks_exact(stride),
        ) {
            out_line.copy_from_slice(&in_line[..width * 3]);
        }
        drop(frame);

        // Create tensor from image data
        let img_tensor = Tensor::<NdArray, 3>::from_data(
            TensorData::new(out_data, [height, width, 3])
                .convert::<<NdArray as Backend>::FloatElem>(),
            &state.device,
        )
        // [H, W, C] -> [C, H, W]
        .permute([2, 0, 1])
        .unsqueeze::<4>(); // [B, C, H, W]

        // Forward pass
        let out = state.model.forward(img_tensor);

        // Post-processing
        let [num_batches, num_boxes, num_columns] = out.dims();
        assert_eq!(num_batches, 1); // we only passed a single batch in
        assert!(num_columns > 4 + 1); // Bounding box (4) and box confidence (1)

        gst::log!(
            CAT,
            imp = self,
            "Inferred {num_boxes} detections with {} classes",
            num_columns - 4 - 1
        );

        let out = out.squeeze::<2>(0); // Only keep the first batch, result is [num_boxes, 4 + 1 + num_classes]
        let tensor_data =
            gst::Buffer::from_slice(VecWrapper(out.into_data().into_vec::<f32>().unwrap()));

        let tensor = gst_analytics::Tensor::new_simple(
            glib::Quark::from_static_str(YOLOX_OUT),
            gst_analytics::TensorDataType::Float32,
            tensor_data,
            gst_analytics::TensorDimOrder::RowMajor,
            &[num_boxes, num_columns],
        );

        let mut meta = gst_analytics::TensorMeta::add(buffer);
        meta.set(glib::Slice::from([tensor]));

        Ok(gst::FlowSuccess::Ok)
    }
}
