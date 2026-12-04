//! OpenH264-backed H.264 decoder implementing [`rsmpeg_codec::Decoder`].
//!
//! Converts AVCC (length-prefixed) samples to Annex B via
//! [`crate::h264_bitstream`], then decodes to tightly packed YUV420P
//! [`Frame`]s. OpenH264 returns pictures in display order (B-frame reordering
//! happens inside the decoder), while packets arrive in decode order, so each
//! output picture is stamped with the SMALLEST outstanding input timestamp
//! (see [`pop_output_pts`]) rather than the oldest one.

use std::collections::VecDeque;

use openh264::formats::YUVSource;
use rsmpeg_codec::{CodecId, CodecParameters, DecodeStatus, Decoder, Frame, Packet, PictureType};
use rsmpeg_util::{PixelFormat, Rational, RsError, RsResult, SampleFormat};
use tracing::warn;

use crate::h264_bitstream::{
    avcc_extradata_to_annex_b, avcc_nal_length_size, packet_for_decoder, H264BitstreamFormat,
};

/// OpenH264 decoder wrapper for the rsmpeg send/receive `Decoder` trait.
pub struct OpenH264Decoder {
    decoder: openh264::decoder::Decoder,
    params: CodecParameters,
    bitstream_format: H264BitstreamFormat,
    sps_pps_prefix: Option<Vec<u8>>,
    sps_pps_sent: bool,
    pending: VecDeque<Frame>,
    /// Outstanding input timestamps: one entry per successfully submitted packet
    /// whose picture has not been output yet (consumed smallest-first).
    pts_queue: VecDeque<Option<i64>>,
    /// PTS stamped on the most recently output picture; entries at or below it
    /// belong to pictures the decoder will never output and are discarded.
    last_out_pts: Option<i64>,
    last_time_base: Rational,
    eof: bool,
}

impl OpenH264Decoder {
    /// Create a decoder with default parameters (H.264, Annex B, unknown size).
    pub fn new() -> RsResult<Self> {
        Self::from_params(&CodecParameters::new(CodecId::H264))
    }

    /// Construct from [`CodecParameters`].
    ///
    /// Uses:
    /// - `extradata` as optional avcC (SPS/PPS + NAL length size)
    /// - `width` / `height` when known (updated again on first decoded frame)
    /// - `h264_bitstream_format` when extradata is absent
    pub fn from_params(params: &CodecParameters) -> RsResult<Self> {
        if params.codec_id != CodecId::H264 && params.codec_id != CodecId::Unknown {
            return Err(RsError::Unsupported(
                format!(
                    "OpenH264Decoder only supports H.264, got {}",
                    params.codec_id.name()
                )
                .into(),
            ));
        }

        let mut params = params.clone();
        params.codec_id = CodecId::H264;
        params.media_type = CodecId::H264.media_type();
        if params.pixel_format.is_none() {
            params.pixel_format = Some(PixelFormat::Yuv420P);
        }

        let (sps_pps_prefix, bitstream_format) = resolve_bitstream(&params);

        Ok(Self {
            decoder: create_decoder()?,
            params,
            bitstream_format,
            sps_pps_prefix,
            sps_pps_sent: false,
            pending: VecDeque::new(),
            pts_queue: VecDeque::new(),
            last_out_pts: None,
            last_time_base: Rational::new(1, 1000),
            eof: false,
        })
    }

    /// Construct from optional avcC extradata and known dimensions.
    pub fn with_extradata(
        extradata: Option<&[u8]>,
        width: Option<usize>,
        height: Option<usize>,
    ) -> RsResult<Self> {
        let mut params = CodecParameters::new(CodecId::H264);
        params.width = width;
        params.height = height;
        params.pixel_format = Some(PixelFormat::Yuv420P);
        if let Some(extra) = extradata {
            params.extradata = Some(extra.to_vec());
            if let Ok(n) = avcc_nal_length_size(extra) {
                params.h264_bitstream_format = rsmpeg_codec::H264BitstreamFormat::Avcc {
                    nal_length_size: n as u8,
                };
            }
        }
        Self::from_params(&params)
    }

    fn submit_annex_b(&mut self, annex_b: &[u8], pts: Option<i64>) -> RsResult<()> {
        self.pts_queue.push_back(pts);
        match self.decoder.decode(annex_b) {
            Ok(Some(yuv)) => {
                let out_pts = next_output_pts(&mut self.pts_queue, &mut self.last_out_pts);
                let frame = yuv_to_frame(&yuv, out_pts, self.last_time_base);
                self.update_params_from_frame(&frame);
                self.pending.push_back(frame);
                Ok(())
            }
            Ok(None) => Ok(()),
            Err(e) => {
                // A single corrupt packet must not kill playback: drop the PTS
                // we just queued and warn instead of propagating a hard error.
                let _ = self.pts_queue.pop_back();
                warn!("OpenH264 decode failed (corrupt packet?); skipping: {e}");
                Ok(())
            }
        }
    }

    fn drain_flush(&mut self) {
        // Convert all flushed YUV buffers to owned Frames before touching `self`
        // again (DecodedYUV borrows the decoder).
        let time_base = self.last_time_base;
        let mut owned = Vec::new();
        match self.decoder.flush_remaining() {
            Ok(frames) => {
                for yuv in frames {
                    let pts = next_output_pts(&mut self.pts_queue, &mut self.last_out_pts);
                    owned.push(yuv_to_frame(&yuv, pts, time_base));
                }
            }
            Err(_) => {
                // Best-effort flush; ignore decoder flush errors at EOS.
            }
        }
        for frame in owned {
            self.update_params_from_frame(&frame);
            self.pending.push_back(frame);
        }
    }

    fn update_params_from_frame(&mut self, frame: &Frame) {
        if frame.width > 0 {
            self.params.width = Some(frame.width);
        }
        if frame.height > 0 {
            self.params.height = Some(frame.height);
        }
        self.params.pixel_format = Some(PixelFormat::Yuv420P);
    }

    fn recreate_decoder(&mut self) -> RsResult<()> {
        self.pending.clear();
        self.pts_queue.clear();
        self.last_out_pts = None;
        self.eof = false;
        self.sps_pps_sent = false;
        self.decoder = create_decoder()?;
        Ok(())
    }
}

impl Decoder for OpenH264Decoder {
    fn codec_id(&self) -> CodecId {
        CodecId::H264
    }

    fn send_packet(&mut self, packet: Option<&Packet>) -> RsResult<()> {
        match packet {
            Some(pkt) => {
                if self.eof {
                    return Err(RsError::Codec(
                        "cannot send packet after end-of-stream; call reset() first".into(),
                    ));
                }
                self.last_time_base = pkt.time_base;
                let annex_b = packet_for_decoder(
                    &pkt.data,
                    self.bitstream_format,
                    self.sps_pps_prefix.as_deref(),
                    self.sps_pps_sent,
                )
                .map_err(|e| RsError::InvalidData(format!("H.264 bitstream: {e}").into()))?;

                if annex_b.is_empty() {
                    return Err(RsError::InvalidData(
                        "H.264 packet conversion produced empty Annex B buffer".into(),
                    ));
                }

                self.sps_pps_sent = true;
                let pts = pkt.pts.or(pkt.dts);
                self.submit_annex_b(&annex_b, pts)?;
                Ok(())
            }
            None => {
                self.eof = true;
                self.drain_flush();
                Ok(())
            }
        }
    }

    fn receive_frame(&mut self) -> RsResult<DecodeStatus> {
        if let Some(frame) = take_display_order(&mut self.pending) {
            return Ok(DecodeStatus::Frame(frame));
        }
        if self.eof {
            Ok(DecodeStatus::EndOfStream)
        } else {
            Ok(DecodeStatus::NeedMoreInput)
        }
    }

    fn reset(&mut self) -> RsResult<()> {
        self.recreate_decoder()
    }

    fn get_parameters(&self) -> CodecParameters {
        self.params.clone()
    }
}

/// Upper bound on outstanding timestamps; entries beyond this (e.g. left behind by
/// packets that never produced a picture) are discarded oldest-first.
const MAX_OUTSTANDING_PTS: usize = 32;

/// Timestamp for the next picture leaving the decoder.
///
/// The decoder emits pictures in presentation order, so the next picture's PTS is
/// the smallest timestamp still outstanding. Falls back to FIFO when any entry is
/// missing a timestamp (nothing to sort by).
fn pop_output_pts(queue: &mut VecDeque<Option<i64>>) -> Option<i64> {
    while queue.len() > MAX_OUTSTANDING_PTS {
        queue.pop_front();
    }
    if queue.iter().all(Option::is_some) {
        let idx = queue
            .iter()
            .enumerate()
            .min_by_key(|(_, p)| p.unwrap_or(i64::MAX))
            .map(|(i, _)| i)?;
        queue.remove(idx).flatten()
    } else {
        queue.pop_front().flatten()
    }
}

/// [`pop_output_pts`] after discarding stale entries: pictures leave the decoder
/// in increasing PTS order, so a timestamp not above the previous output belongs
/// to a packet that never produced a picture (e.g. a decode error). Left in place
/// it would be taken "smallest first" and stamp every later picture too early,
/// which makes the scheduler drop all of them as late.
fn next_output_pts(queue: &mut VecDeque<Option<i64>>, last_out: &mut Option<i64>) -> Option<i64> {
    if let Some(last) = *last_out {
        queue.retain(|p| p.map_or(true, |p| p > last));
    }
    let pts = pop_output_pts(queue);
    if pts.is_some() {
        *last_out = pts;
    }
    pts
}

/// Take the next frame in display (PTS) order from `pending`.
///
/// If every queued frame has a PTS, the smallest-PTS frame is returned
/// (correct B-frame display order). Otherwise falls back to FIFO.
fn take_display_order(pending: &mut VecDeque<Frame>) -> Option<Frame> {
    if pending.is_empty() {
        return None;
    }
    if pending.iter().all(|f| f.pts.is_some()) {
        let mut best = 0usize;
        for i in 1..pending.len() {
            if pending[i].pts < pending[best].pts {
                best = i;
            }
        }
        return pending.remove(best);
    }
    pending.pop_front()
}

fn create_decoder() -> RsResult<openh264::decoder::Decoder> {
    openh264::decoder::Decoder::with_api_config(
        openh264::OpenH264API::from_source(),
        openh264::decoder::DecoderConfig::new()
            .flush_after_decode(openh264::decoder::Flush::NoFlush),
    )
    .map_err(|e| RsError::Codec(format!("OpenH264 init failed: {e}").into()))
}

/// Resolve SPS/PPS prefix and container bitstream format from codec params.
fn resolve_bitstream(params: &CodecParameters) -> (Option<Vec<u8>>, H264BitstreamFormat) {
    if let Some(ref avcc) = params.extradata {
        match (avcc_nal_length_size(avcc), avcc_extradata_to_annex_b(avcc)) {
            (Ok(n), Ok(annex)) => {
                return (
                    Some(annex),
                    H264BitstreamFormat::Avcc { nal_length_size: n },
                );
            }
            (Ok(n), Err(_)) => {
                return (None, H264BitstreamFormat::Avcc { nal_length_size: n });
            }
            _ => {}
        }
    }

    match params.h264_bitstream_format {
        rsmpeg_codec::H264BitstreamFormat::Avcc { nal_length_size } => (
            None,
            H264BitstreamFormat::Avcc {
                nal_length_size: nal_length_size as usize,
            },
        ),
        rsmpeg_codec::H264BitstreamFormat::AnnexB => (None, H264BitstreamFormat::AnnexB),
        rsmpeg_codec::H264BitstreamFormat::Unknown => {
            // Prefer AVCC length 4 for MP4-like containers without clear signal.
            (None, H264BitstreamFormat::Avcc { nal_length_size: 4 })
        }
    }
}

/// Copy OpenH264 YUV (possibly padded strides) into a tightly packed YUV420P frame.
fn yuv_to_frame(yuv: &impl YUVSource, pts: Option<i64>, time_base: Rational) -> Frame {
    let (w, h) = yuv.dimensions();
    let (y_stride, u_stride, v_stride) = yuv.strides();
    let mut frame = Frame::new_video(w, h, PixelFormat::Yuv420P);
    frame.pts = pts;
    frame.time_base = time_base;
    frame.sample_format = SampleFormat::None;
    frame.pict_type = PictureType::None;
    frame.key_frame = false;

    if w == 0 || h == 0 {
        return frame;
    }

    let y_src = yuv.y();
    let u_src = yuv.u();
    let v_src = yuv.v();

    // Luma: copy `w` bytes per row from possibly padded stride.
    for row in 0..h {
        let src = row * y_stride;
        let dst = row * w;
        if src + w <= y_src.len() && dst + w <= frame.data[0].len() {
            frame.data[0][dst..dst + w].copy_from_slice(&y_src[src..src + w]);
        }
    }

    let cw = w / 2;
    let ch = h / 2;
    for row in 0..ch {
        let u_src_off = row * u_stride;
        let v_src_off = row * v_stride;
        let dst = row * cw;
        if u_src_off + cw <= u_src.len() && dst + cw <= frame.data[1].len() {
            frame.data[1][dst..dst + cw].copy_from_slice(&u_src[u_src_off..u_src_off + cw]);
        }
        if v_src_off + cw <= v_src.len() && dst + cw <= frame.data[2].len() {
            frame.data[2][dst..dst + cw].copy_from_slice(&v_src[v_src_off..v_src_off + cw]);
        }
    }

    frame
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn construct_reset_need_more_input() {
        let mut dec = OpenH264Decoder::new().expect("create decoder");
        assert_eq!(dec.codec_id(), CodecId::H264);
        assert!(matches!(
            dec.receive_frame().unwrap(),
            DecodeStatus::NeedMoreInput
        ));
        dec.reset().unwrap();
        assert!(matches!(
            dec.receive_frame().unwrap(),
            DecodeStatus::NeedMoreInput
        ));
        let p = dec.get_parameters();
        assert_eq!(p.codec_id, CodecId::H264);
    }

    #[test]
    fn from_params_dimensions() {
        let mut params = CodecParameters::new(CodecId::H264);
        params.width = Some(640);
        params.height = Some(360);
        params.h264_bitstream_format = rsmpeg_codec::H264BitstreamFormat::AnnexB;
        let dec = OpenH264Decoder::from_params(&params).unwrap();
        let got = dec.get_parameters();
        assert_eq!(got.width, Some(640));
        assert_eq!(got.height, Some(360));
        assert_eq!(got.pixel_format, Some(PixelFormat::Yuv420P));
    }

    #[test]
    fn with_extradata_avcc() {
        // Minimal-looking avcC used by h264_bitstream tests.
        let avcc: Vec<u8> = vec![
            0x01, 0x42, 0x00, 0x1e, 0xff, 0xe1, 0x00, 0x0a, 0x67, 0x42, 0x00, 0x1e, 0x8d, 0x00,
            0x00, 0x03, 0x00, 0x01, 0x01, 0x00, 0x04, 0x68, 0xce, 0x06, 0xe2,
        ];
        let dec = OpenH264Decoder::with_extradata(Some(&avcc), Some(320), Some(240)).unwrap();
        let p = dec.get_parameters();
        assert_eq!(p.width, Some(320));
        assert_eq!(p.height, Some(240));
        assert!(p.extradata.is_some());
    }

    #[test]
    fn flush_without_input_is_eos() {
        let mut dec = OpenH264Decoder::new().unwrap();
        dec.send_packet(None).unwrap();
        assert!(matches!(
            dec.receive_frame().unwrap(),
            DecodeStatus::EndOfStream
        ));
        dec.reset().unwrap();
        assert!(matches!(
            dec.receive_frame().unwrap(),
            DecodeStatus::NeedMoreInput
        ));
    }

    #[test]
    fn empty_annex_b_submit_need_more_or_ok() {
        let mut params = CodecParameters::new(CodecId::H264);
        params.h264_bitstream_format = rsmpeg_codec::H264BitstreamFormat::AnnexB;
        let mut dec = OpenH264Decoder::from_params(&params).unwrap();
        // AUD NAL (type 9) — typically produces no picture.
        let annex_b = [0u8, 0, 0, 1, 0x09, 0x10];
        match dec.submit_annex_b(&annex_b, Some(42)) {
            Ok(()) => {
                let status = dec.receive_frame().unwrap();
                assert!(matches!(
                    status,
                    DecodeStatus::NeedMoreInput | DecodeStatus::Frame(_)
                ));
            }
            Err(_) => {
                // Incomplete NAL is acceptable for this smoke test.
            }
        }
    }

    #[test]
    fn rejects_non_h264_codec_id() {
        let params = CodecParameters::new(CodecId::Hevc);
        assert!(OpenH264Decoder::from_params(&params).is_err());
    }

    #[test]
    fn yuv_plane_sizes_match_frame_new_video() {
        // Synthetic tight YUV420 source to validate plane packing.
        struct TightYuv {
            y: Vec<u8>,
            u: Vec<u8>,
            v: Vec<u8>,
            w: usize,
            h: usize,
        }
        impl YUVSource for TightYuv {
            fn dimensions(&self) -> (usize, usize) {
                (self.w, self.h)
            }
            fn strides(&self) -> (usize, usize, usize) {
                (self.w, self.w / 2, self.w / 2)
            }
            fn y(&self) -> &[u8] {
                &self.y
            }
            fn u(&self) -> &[u8] {
                &self.u
            }
            fn v(&self) -> &[u8] {
                &self.v
            }
        }

        let w = 16;
        let h = 8;
        let src = TightYuv {
            y: vec![16; w * h],
            u: vec![128; (w / 2) * (h / 2)],
            v: vec![128; (w / 2) * (h / 2)],
            w,
            h,
        };
        let frame = yuv_to_frame(&src, Some(7), Rational::new(1, 30));
        assert_eq!(frame.width, w);
        assert_eq!(frame.height, h);
        assert_eq!(frame.pixel_format, PixelFormat::Yuv420P);
        assert_eq!(frame.pts, Some(7));
        assert_eq!(frame.data.len(), 3);
        assert_eq!(frame.data[0].len(), w * h);
        assert_eq!(frame.data[1].len(), (w / 2) * (h / 2));
        assert_eq!(frame.data[2].len(), (w / 2) * (h / 2));
        assert_eq!(frame.linesize, vec![w, w / 2, w / 2]);
    }

    #[test]
    fn take_display_order_returns_smallest_pts_first() {
        use rsmpeg_codec::Frame;

        let mut pending: VecDeque<Frame> = VecDeque::new();
        let mut f3 = Frame::new_video(2, 2, PixelFormat::Yuv420P);
        f3.pts = Some(3);
        let mut f1 = Frame::new_video(2, 2, PixelFormat::Yuv420P);
        f1.pts = Some(1);
        let mut f2 = Frame::new_video(2, 2, PixelFormat::Yuv420P);
        f2.pts = Some(2);
        // Inserted in PTS order [3, 1, 2].
        pending.push_back(f3);
        pending.push_back(f1);
        pending.push_back(f2);

        assert_eq!(take_display_order(&mut pending).unwrap().pts, Some(1));
        assert_eq!(take_display_order(&mut pending).unwrap().pts, Some(2));
        assert_eq!(take_display_order(&mut pending).unwrap().pts, Some(3));
        assert!(take_display_order(&mut pending).is_none());
    }

    #[test]
    fn take_display_order_falls_back_to_fifo_when_pts_missing() {
        use rsmpeg_codec::Frame;

        let mut pending: VecDeque<Frame> = VecDeque::new();
        let mut a = Frame::new_video(2, 2, PixelFormat::Yuv420P);
        a.pts = Some(10);
        let mut b = Frame::new_video(2, 2, PixelFormat::Yuv420P);
        b.pts = None;
        let mut c = Frame::new_video(2, 2, PixelFormat::Yuv420P);
        c.pts = Some(1);
        // Mixed timestamps → FIFO insertion order [10, None, 1] must be preserved.
        pending.push_back(a);
        pending.push_back(b);
        pending.push_back(c);

        assert_eq!(take_display_order(&mut pending).unwrap().pts, Some(10));
        assert_eq!(take_display_order(&mut pending).unwrap().pts, None);
        assert_eq!(take_display_order(&mut pending).unwrap().pts, Some(1));
        assert!(take_display_order(&mut pending).is_none());
    }

    #[test]
    fn reset_clears_pending_and_pts() {
        let mut dec = OpenH264Decoder::new().expect("create decoder");
        // Simulate queued output/state that must NOT survive a reset.
        let mut f = Frame::new_video(2, 2, PixelFormat::Yuv420P);
        f.pts = Some(5);
        dec.pending.push_back(f);
        dec.pts_queue.push_back(Some(5));
        dec.eof = true;

        // Precondition: state is non-empty before reset.
        assert!(!dec.pending.is_empty());
        assert!(!dec.pts_queue.is_empty());
        assert!(dec.eof);

        dec.reset().unwrap();

        assert!(dec.pending.is_empty(), "reset() must clear pending frames");
        assert!(dec.pts_queue.is_empty(), "reset() must clear the PTS FIFO");
        assert!(!dec.eof, "reset() must clear the EOF flag");

        // After a clean reset, a fresh receive must need more input rather
        // than replaying a stale frame.
        assert!(matches!(
            dec.receive_frame().unwrap(),
            DecodeStatus::NeedMoreInput
        ));
    }

    #[test]
    fn reset_after_flush_clears_eof() {
        let mut dec = OpenH264Decoder::new().unwrap();
        dec.send_packet(None).unwrap();
        assert!(matches!(
            dec.receive_frame().unwrap(),
            DecodeStatus::EndOfStream
        ));

        // reset() must undo the EOF set during the flush so playback can
        // resume after a seek.
        dec.reset().unwrap();
        assert!(!dec.eof);
        assert!(matches!(
            dec.receive_frame().unwrap(),
            DecodeStatus::NeedMoreInput
        ));
    }

    #[test]
    fn submit_annex_b_swallows_corrupt_packet() {
        use rsmpeg_codec::H264BitstreamFormat;

        let mut params = CodecParameters::new(CodecId::H264);
        params.h264_bitstream_format = H264BitstreamFormat::AnnexB;
        let mut dec = OpenH264Decoder::from_params(&params).unwrap();

        // Garbage Annex B that cannot decode into a picture.
        let garbage = [0u8, 0, 0, 1, 0x88, 0x84, 0x21, 0x00];

        // A single corrupt packet must be tolerated (no panic, no hard
        // error) so it does not kill playback.
        let res = dec.submit_annex_b(&garbage, Some(99));
        assert!(
            res.is_ok(),
            "corrupt packet should be tolerated, not propagated as an error"
        );

        // Decoder must remain usable afterwards.
        assert!(matches!(
            dec.receive_frame().unwrap(),
            DecodeStatus::NeedMoreInput
        ));
    }

    #[test]
    fn submit_annex_b_does_not_leak_pts_entries_on_corrupt_input() {
        use rsmpeg_codec::H264BitstreamFormat;

        let mut params = CodecParameters::new(CodecId::H264);
        params.h264_bitstream_format = H264BitstreamFormat::AnnexB;
        let mut dec = OpenH264Decoder::from_params(&params).unwrap();
        let garbage = [0u8, 0, 0, 1, 0x88, 0x84, 0x21, 0x00];

        // Every corrupt packet must clean up its queued PTS; otherwise the
        // FIFO (and its memory) grows without bound during playback of a
        // stream we cannot decode.
        for i in 0..32 {
            dec.submit_annex_b(&garbage, Some(i)).unwrap();
        }
        assert!(
            dec.pts_queue.len() <= dec.pending.len(),
            "pts_queue ({}) must not outgrow pending frames ({})",
            dec.pts_queue.len(),
            dec.pending.len()
        );
        // Still usable afterwards.
        dec.send_packet(None).unwrap();
        assert!(matches!(
            dec.receive_frame().unwrap(),
            DecodeStatus::EndOfStream
        ));
    }

    #[test]
    fn send_packet_after_eof_requires_reset() {
        // The decoder refuses packets after the flush and says so, instead of
        // silently accepting data it will never emit.
        let mut params = CodecParameters::new(CodecId::H264);
        params.h264_bitstream_format = rsmpeg_codec::H264BitstreamFormat::AnnexB;
        let mut dec = OpenH264Decoder::from_params(&params).unwrap();
        dec.send_packet(None).unwrap();

        let mut pkt = Packet::new(vec![0, 0, 0, 1, 0x09, 0x10].into(), 0);
        pkt.time_base = Rational::new(1, 30);
        let err = dec.send_packet(Some(&pkt)).unwrap_err();
        assert!(matches!(err, RsError::Codec(_)), "got {err:?}");

        // reset() makes it usable again.
        dec.reset().unwrap();
        assert!(dec.send_packet(Some(&pkt)).is_ok());
    }

    #[test]
    fn output_pts_follow_presentation_order_for_b_frame_streams() {
        // Decode order I0 P3 B1 B2 P6 B4 B5 with a 1-picture decoder delay.
        let decode_order = [0i64, 3, 1, 2, 6, 4, 5];
        let mut q = VecDeque::new();
        let mut out = Vec::new();
        for (n, pts) in decode_order.iter().enumerate() {
            q.push_back(Some(*pts));
            if n >= 1 {
                out.push(pop_output_pts(&mut q));
            }
        }
        while !q.is_empty() {
            out.push(pop_output_pts(&mut q));
        }
        let out: Vec<i64> = out.into_iter().map(Option::unwrap).collect();
        assert_eq!(out, vec![0, 1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn stale_pts_left_by_lost_pictures_are_discarded() {
        // Packets 2 and 3 failed to produce pictures; picture 4 was output. The
        // leftover 2 and 3 must not stamp the next picture (5).
        let mut last = Some(4);
        let mut q: VecDeque<Option<i64>> = VecDeque::from(vec![Some(2), Some(3), Some(5)]);
        assert_eq!(next_output_pts(&mut q, &mut last), Some(5));
        assert!(q.is_empty());
        assert_eq!(last, Some(5));
    }

    #[test]
    fn output_pts_fall_back_to_fifo_and_stay_bounded() {
        let mut q: VecDeque<Option<i64>> = VecDeque::from(vec![Some(5), None, Some(1)]);
        assert_eq!(pop_output_pts(&mut q), Some(5));
        assert_eq!(pop_output_pts(&mut q), None);
        assert_eq!(pop_output_pts(&mut q), Some(1));
        assert_eq!(pop_output_pts(&mut q), None);
        let mut q: VecDeque<Option<i64>> = (0..100).map(Some).collect();
        assert_eq!(pop_output_pts(&mut q), Some(68));
        assert!(q.len() < MAX_OUTSTANDING_PTS);
    }
}
