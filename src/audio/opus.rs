//! A safe handle on the Rust translation of libopus.

use std::ptr::NonNull;
use unsafe_libopus::{
    OPUS_BAD_ARG, OPUS_INVALID_PACKET, OPUS_OK, OpusDecoder as RawDecoder, opus_decode_float,
    opus_decoder_create, opus_decoder_destroy, opus_decoder_init, opus_packet_get_nb_samples,
};

/// Opus pre-skip, end padding and seeks all use 48 kHz frames.
pub(super) const RATE: u32 = 48_000;
/// The longest Opus packet is 120 ms.
pub(super) const MAX_FRAME: usize = RATE as usize * 120 / 1_000;

pub(super) struct OpusDecoder {
    raw: NonNull<RawDecoder>,
    channels: usize,
}

// SAFETY: this handle owns the decoder state and accesses it exclusively.
unsafe impl Send for OpusDecoder {}

impl OpusDecoder {
    pub(super) fn new(channels: usize) -> Result<Self, String> {
        // Keep the output stride identical to libopus's even on a narrowing cast.
        if !matches!(channels, 1 | 2) {
            return Err(format!("unsupported Opus channel count: {channels}"));
        }
        let mut error = 0;
        // SAFETY: `error` outlives the call. Creation returns null on failure.
        let raw = unsafe { opus_decoder_create(RATE as i32, channels as i32, &mut error) };
        let raw = NonNull::new(raw)
            .ok_or_else(|| format!("libopus could not create a decoder (error {error})"))?;
        Ok(Self { raw, channels })
    }

    /// Count down leading `skip` across packets and trim the tail in frames.
    pub(super) fn decode_into(
        &mut self,
        packet: &mut [u8],
        out: &mut Vec<f32>,
        skip: &mut usize,
        trim_end: usize,
    ) -> Result<(), i32> {
        let len = i32::try_from(packet.len()).map_err(|_| OPUS_BAD_ARG)?;
        let frame_size = if len == 0 {
            // With no packet libopus conceals a loss of the requested duration.
            MAX_FRAME
        } else {
            // SAFETY: libopus only reads the header within these `len` bytes.
            let n = unsafe { opus_packet_get_nb_samples(packet.as_ptr(), len, RATE as i32) };
            if !(1..=MAX_FRAME as i32).contains(&n) {
                return Err(OPUS_INVALID_PACKET);
            }
            n as usize
        };
        out.reserve(frame_size * self.channels);
        let old_len = out.len();
        let spare = out.spare_capacity_mut();
        // SAFETY: libopus gets exclusive packet bytes and room for frame_size frames.
        let frames = unsafe {
            opus_decode_float(
                self.raw.as_ptr(),
                packet.as_mut_ptr(),
                len,
                spare.as_mut_ptr().cast::<f32>(),
                frame_size as i32,
                0,
            )
        };
        if frames < 0 {
            return Err(frames);
        }
        if frames > frame_size as i32 {
            return Err(OPUS_INVALID_PACKET);
        }
        let frames = frames as usize;
        let skipped = (*skip).min(frames);
        *skip -= skipped;
        let kept = (frames - skipped).saturating_sub(trim_end);
        if skipped != 0 && kept != 0 {
            spare.copy_within(skipped * self.channels..(skipped + kept) * self.channels, 0);
        }
        // SAFETY: libopus initialised all kept samples, now at the start of spare.
        unsafe { out.set_len(old_len + kept * self.channels) };
        Ok(())
    }

    /// Clears the decoder's history in place, as after a seek.
    pub(super) fn reset(&mut self) -> Result<(), String> {
        // SAFETY: the decoder is exclusively owned and was created for these channels.
        let err =
            unsafe { opus_decoder_init(self.raw.as_ptr(), RATE as i32, self.channels as i32) };
        if err == OPUS_OK {
            return Ok(());
        }
        *self = Self::new(self.channels)?;
        Ok(())
    }
}

impl Drop for OpusDecoder {
    fn drop(&mut self) {
        // SAFETY: `raw` came from `opus_decoder_create` and is freed once.
        unsafe { opus_decoder_destroy(self.raw.as_ptr()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skip_spans_packets_and_trim_keeps_the_correct_interleaved_samples() {
        // A 20 ms CELT packet with a deterministic payload, decoded twice.
        for channels in [1, 2] {
            let mut decoder = OpusDecoder::new(channels).unwrap();
            let mut packet = [0xfc; 64];
            let mut full = Vec::new();
            for _ in 0..2 {
                decoder
                    .decode_into(&mut packet, &mut full, &mut 0, 0)
                    .unwrap();
            }
            assert_eq!(full.len(), 1_920 * channels);
            decoder.reset().unwrap();
            let mut out = vec![1.0, -1.0];
            let mut skip = 1_120;
            decoder
                .decode_into(&mut packet, &mut out, &mut skip, 0)
                .unwrap();
            assert_eq!(out, [1.0, -1.0]);
            assert_eq!(skip, 160);
            decoder
                .decode_into(&mut packet, &mut out, &mut skip, 40)
                .unwrap();
            assert_eq!(skip, 0);
            assert_eq!(&out[..2], &[1.0, -1.0]);
            assert_eq!(&out[2..], &full[1_120 * channels..1_880 * channels]);
        }
    }

    #[test]
    fn full_length_celt_packets_fit_at_every_frame_duration() {
        let mut decoder = OpusDecoder::new(2).unwrap();
        let mut out = Vec::with_capacity(2 * MAX_FRAME);
        // Alternate mono and stereo packets with a fixed stereo output.
        for (toc, count) in [(0xff, 6), (0xf3, 12), (0xef, 24), (0xe3, 48)] {
            let mut packet = vec![toc, count];
            packet.extend([0xff, 0xfe].repeat(usize::from(count)));
            out.clear();
            decoder
                .decode_into(&mut packet, &mut out, &mut 0, 0)
                .unwrap();
            assert_eq!(out.len(), 2 * MAX_FRAME);
            assert!(out.iter().all(|sample| sample.is_finite()));
        }
    }

    #[test]
    fn a_missing_celt_frame_preserves_the_timeline() {
        for channels in [1, 2] {
            let mut decoder = OpusDecoder::new(channels).unwrap();
            let mut out = Vec::new();
            // A TOC byte alone asks for concealment after the initial frame.
            for packet in [&mut [0xfc, 0xff, 0xfe][..], &mut [0xfc], &mut [0xfc; 64]] {
                decoder.decode_into(packet, &mut out, &mut 0, 0).unwrap();
            }
            assert_eq!(out.len(), 3 * 960 * channels);
            assert!(out.iter().all(|s| s.is_finite()));
        }
    }

    #[test]
    fn invalid_packets_do_not_consume_skip_or_publish_samples() {
        let mut decoder = OpusDecoder::new(2).unwrap();
        let mut out = vec![1.0, -1.0];
        let mut skip = 900;
        let capacity = out.capacity();
        // Missing, zero and oversized frame counts are known from the header.
        for mut packet in [vec![0xfb], vec![0xfb, 0], vec![0xfb, 7]] {
            assert!(
                decoder
                    .decode_into(&mut packet, &mut out, &mut skip, 0)
                    .is_err()
            );
            assert_eq!(out.capacity(), capacity);
        }
        // An odd payload cannot split into two equal frames.
        assert!(
            decoder
                .decode_into(&mut [0xf9, 1], &mut out, &mut skip, 0)
                .is_err()
        );
        assert_eq!(skip, 900);
        // Overlapping trims still consume the leading frames and append nothing.
        decoder
            .decode_into(&mut [0xfc], &mut out, &mut skip, usize::MAX)
            .unwrap();
        assert_eq!(skip, 0);
        assert_eq!(out, [1.0, -1.0]);
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn rejects_channel_counts_that_narrow_to_mono_or_stereo() {
        for channels in [1, 2] {
            assert!(OpusDecoder::new((1 << 32) + channels).is_err());
        }
    }
}
