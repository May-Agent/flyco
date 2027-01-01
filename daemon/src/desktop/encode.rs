//! Frames into the stream: RGBA capture to I420, the AV1 encoder, and
//! PNG for the agent's screenshots.
//!
//! The encoder is rav1e, embedded — the licence-clean AV1 the stream is
//! built around. One frame in produces at most one packet out under
//! `low_latency`, which is what lets a dropped chunk mean a dropped
//! frame rather than a stalled pipeline.

use std::time::Duration;

use rav1e::data::{FrameType, Rational};
use rav1e::prelude::{
    ChromaSamplePosition, ChromaSampling, Config, Context, EncoderConfig, EncoderStatus,
    FrameParameters, FrameTypeOverride, PixelRange, Tune,
};

use crate::config::ComputerConfig;
use crate::desktop::x11::Image;

/// The AV1 encoder over one display's geometry.
///
/// rav1e writes the sequence header into the first packet's OBU stream
/// itself (encoder.rs), so each `keyframe` chunk is a self-sufficient
/// temporal unit a decoder can start from cold — the room replays from
/// the newest one when a watcher joins.
#[derive(Debug)]
pub struct Encoder {
    /// The rav1e context.
    context: Context<u8>,
    /// The cadence, for the supervisor's frame clock.
    fps: u32,
}

/// One encoded temporal unit.
#[derive(Debug)]
pub struct Packet {
    /// Whether a decoder can start from this packet.
    pub keyframe: bool,
    /// The encoded bytes — sequence header included on keyframes.
    pub bytes: Vec<u8>,
}

/// Everything the encode path can fail with.
#[derive(Debug, thiserror::Error)]
pub enum EncodeError {
    /// The encoder rejected the configuration.
    #[error("the encoder refused the configuration: {0}")]
    Config(#[from] rav1e::config::InvalidConfig),
    /// A frame or the drain failed inside rav1e.
    #[error("the encoder failed: {0:?}")]
    Encode(EncoderStatus),
}

impl Encoder {
    /// Builds the encoder for one display.
    ///
    /// Low-latency, speed-preset fastest: the display produces a few
    /// frames a second against a shared VM's cores, and every millisecond
    /// of lookahead is latency the user feels.
    pub fn new(config: &ComputerConfig) -> Result<Self, EncodeError> {
        let mut encoder = EncoderConfig::with_speed_preset(10);
        encoder.width = config.width as usize;
        encoder.height = config.height as usize;
        encoder.time_base = Rational {
            num: 1,
            den: u64::from(config.fps),
        };
        encoder.bit_depth = 8;
        encoder.chroma_sampling = ChromaSampling::Cs420;
        encoder.chroma_sample_position = ChromaSamplePosition::Unknown;
        encoder.pixel_range = PixelRange::Full;
        encoder.low_latency = true;
        // Constant-quality rather than a bitrate target: a text screen is
        // nearly free between keystrokes, and the expensive frames are
        // exactly the ones worth paying for.
        encoder.bitrate = 0;
        encoder.quantizer = 80;
        encoder.tune = Tune::Psychovisual;
        // A GOP long enough to save real egress, short enough that a
        // resync never costs more than a couple of seconds of stream.
        encoder.max_key_frame_interval = u64::from(config.fps) * 8;
        encoder.min_key_frame_interval = u64::from(config.fps);

        let context = Config::new().with_encoder_config(encoder).new_context()?;
        Ok(Self {
            context,
            fps: config.fps,
        })
    }

    /// The configured cadence.
    pub const fn fps(&self) -> u32 {
        self.fps
    }

    /// Encodes one captured frame.
    ///
    /// `force_keyframe` overrides the GOP schedule — a dropped chunk or a
    /// watcher joining mid-stream asks for it. The sequence header rides
    /// in front of every keyframe so a chunk is all a decoder needs.
    ///
    /// Under `low_latency` a frame produces at most one packet, so the
    /// drain is a single receive rather than a queue.
    pub fn encode(
        &mut self,
        image: &Image,
        force_keyframe: bool,
    ) -> Result<Option<Packet>, EncodeError> {
        let mut frame = self.context.new_frame();
        fill_i420(&mut frame, image);
        if force_keyframe {
            self.context
                .send_frame((
                    frame,
                    FrameParameters {
                        frame_type_override: FrameTypeOverride::Key,
                        ..Default::default()
                    },
                ))
                .map_err(EncodeError::Encode)?;
        } else {
            self.context
                .send_frame(frame)
                .map_err(EncodeError::Encode)?;
        }

        match self.context.receive_packet() {
            // The packet is whole OBUs: rav1e's writer puts the temporal
            // delimiter and sequence header in front of the first frame,
            // and `container_sequence_header` is av1C extradata — not an
            // OBU — so nothing is prepended here.
            Ok(packet) => Ok(Some(Packet {
                keyframe: packet.frame_type == FrameType::KEY,
                bytes: packet.data,
            })),
            // The encoder still holds the frame — under low-latency it is
            // emitted with the next one, so a quiet screen's final packet
            // simply lands a frame late.
            Err(
                EncoderStatus::EnoughData
                | EncoderStatus::NeedMoreData
                | EncoderStatus::LimitReached,
            ) => Ok(None),
            Err(other) => Err(EncodeError::Encode(other)),
        }
    }
}

/// The wall-clock interval between captures.
pub fn frame_interval(fps: u32) -> Duration {
    Duration::from_secs_f64(1.0 / f64::from(fps.max(1)))
}

/// Fills a rav1e frame's I420 planes from RGBA capture.
///
/// BT.601 full-range, chroma box-averaged: a terminal's anti-aliased
/// glyphs survive 4:2:0 better when the sample is the mean of its 2×2
/// rather than its corner.
fn fill_i420(frame: &mut rav1e::prelude::Frame<u8>, image: &Image) {
    let width = image.width as usize;
    let height = image.height as usize;
    let rgba = &image.pixels;

    for (row, plane_row) in frame.planes[0].rows_iter_mut().enumerate() {
        for (col, out) in plane_row.iter_mut().enumerate().take(width) {
            let i = (row * width + col) * 4;
            *out = y_of(rgba[i], rgba[i + 1], rgba[i + 2]);
        }
    }

    let chroma_width = width.div_ceil(2);
    for (plane, is_cb) in [(1, true), (2, false)] {
        let mut rows = frame.planes[plane].rows_iter_mut();
        for crow in 0..height.div_ceil(2) {
            let Some(out_row) = rows.next() else { break };
            for (ccol, out) in out_row.iter_mut().enumerate().take(chroma_width) {
                let mut acc_r = 0u32;
                let mut acc_g = 0u32;
                let mut acc_b = 0u32;
                let mut n = 0u32;
                for dy in 0..2 {
                    for dx in 0..2 {
                        let (y, x) = (crow * 2 + dy, ccol * 2 + dx);
                        if y < height && x < width {
                            let i = (y * width + x) * 4;
                            acc_r += u32::from(rgba[i]);
                            acc_g += u32::from(rgba[i + 1]);
                            acc_b += u32::from(rgba[i + 2]);
                            n += 1;
                        }
                    }
                }
                *out = if is_cb {
                    cb_of(acc_r / n, acc_g / n, acc_b / n)
                } else {
                    cr_of(acc_r / n, acc_g / n, acc_b / n)
                };
            }
        }
    }
}

/// BT.601 luma, full range.
fn y_of(r: u8, g: u8, b: u8) -> u8 {
    let value = (299 * u32::from(r) + 587 * u32::from(g) + 114 * u32::from(b) + 500) / 1000;
    // The formula's ceiling is 255.5, so the only way this fails is a bug
    // in the constants — saturate rather than wrap, and let the
    // saturating be the type's word for it.
    u8::try_from(value).unwrap_or(u8::MAX)
}

/// A difference channel, bounded to a byte — signed until the last step
/// because chroma dips below zero by design.
fn channel(value: i64) -> u8 {
    u8::try_from(value.clamp(0, 255)).unwrap_or(u8::MIN)
}

/// BT.601 blue-difference chroma, full range.
fn cb_of(r: u32, g: u32, b: u32) -> u8 {
    channel((500 * i64::from(b) - 169 * i64::from(r) - 331 * i64::from(g)) / 1000 + 128)
}

/// BT.601 red-difference chroma, full range.
fn cr_of(r: u32, g: u32, b: u32) -> u8 {
    channel((500 * i64::from(r) - 419 * i64::from(g) - 81 * i64::from(b)) / 1000 + 128)
}

/// Encodes a captured frame as PNG, for the agent's `screenshot`.
///
/// The model sees RGB — the alpha a screen never varies is a channel of
/// weight it cannot use.
pub fn png(image: &Image) -> Result<Vec<u8>, super::ipc::IpcError> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, image.width, image.height);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().map_err(|error| {
            super::ipc::IpcError::Encode(format!("the screenshot could not start: {error}"))
        })?;
        let mut rgb = Vec::with_capacity(image.pixels.len() / 4 * 3);
        let (pixels, _rest) = image.pixels.as_chunks::<4>();
        for [r, g, b, _a] in pixels {
            rgb.extend_from_slice(&[*r, *g, *b]);
        }
        writer.write_image_data(&rgb).map_err(|error| {
            super::ipc::IpcError::Encode(format!("the screenshot could not encode: {error}"))
        })?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use mediax_codec::{CodecType, DecodePacket, DecodedPixelLayout, Decoder};

    use super::{Encoder, Image};
    use crate::config::ComputerConfig;

    /// A keyframe chunk carries real AV1 OBUs end to end: the decoder
    /// starts cold on it — the sequence header is inside the packet,
    /// not an av1C prefix — and the solid red frame comes out the other
    /// side with the right dimensions and red chroma.
    #[test]
    fn desktop_av1_keyframe_decodes_cold() {
        let (width, height) = (64_u32, 64_u32);
        let config = ComputerConfig {
            enabled: true,
            width,
            height,
            fps: 8,
        };
        let mut encoder = Encoder::new(&config).expect("the encoder builds");
        let image = Image {
            // Solid red, RGBA.
            pixels: vec![255, 0, 0, 255]
                .into_iter()
                .cycle()
                .take((width * height * 4) as usize)
                .collect(),
            width,
            height,
        };

        let mut packet = None;
        for _ in 0..32 {
            if let Some(next) = encoder.encode(&image, true).expect("a frame encodes")
                && next.keyframe
            {
                packet = Some(next);
                break;
            }
        }
        let packet = packet.expect("a key packet lands inside 32 frames");

        // Temporal delimiter first (0x12 0x00) — never an av1C blob
        // (0x81-prefixed extradata), which is what used to ride in front.
        assert_eq!(
            &packet.bytes[..2],
            &[0x12, 0x00],
            "{:02x?}",
            &packet.bytes[..4]
        );
        assert_ne!(packet.bytes[0], 0x81);

        let mut decoder = Decoder::new(CodecType::Av1, None, 0, 0).expect("a decoder builds");
        let mut frames: Vec<mediax_codec::DecodedFrame> = Vec::new();
        for result in decoder.decode(DecodePacket::new(&packet.bytes, std::time::Duration::ZERO)) {
            frames.push(result.expect("the packet decodes"));
        }
        for result in decoder.drain() {
            frames.push(result.expect("the drain yields whole frames"));
        }
        assert!(!frames.is_empty(), "one keyframe yields a picture");

        let frame = frames.last().expect("the decoded frame");
        assert_eq!(frame.pixel_layout(), DecodedPixelLayout::Nv12);
        assert_eq!((frame.width(), frame.height()), (width, height));

        let mut pixels = vec![0_u8; DecodedPixelLayout::Nv12.packed_len(width, height)];
        frame.copy_to_buffer(&mut pixels);
        let (w, h) = (width as usize, height as usize);
        let luma = &pixels[..w * h];
        let chroma = &pixels[w * h..w * h + w.div_ceil(2) * h.div_ceil(2) * 2];
        // Full-range BT.601 red: Y ~76, Cr rides high — NV12 interleaves
        // U at even offsets, V at odd; sample the middle, off the edge.
        let mid = h / 2 * w + w / 2;
        assert!(
            (60..=95).contains(&luma[mid]),
            "luma {} is not red",
            luma[mid]
        );
        let crow = h / 4;
        let ccol = w / 4;
        let cb = chroma[crow * w + ccol * 2];
        let cr = chroma[crow * w + ccol * 2 + 1];
        assert!(cb < 110, "Cb {cb} is not red chroma");
        assert!(cr > 200, "Cr {cr} is not red chroma");
    }
}
