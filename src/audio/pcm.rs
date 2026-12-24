//! Converts demuxed PCM or a decoder's planar output to interleaved f32.

use symphonia::core::{
    audio::{Audio, AudioSlice, GenericAudioSlice, conv::FromSample, sample::Sample},
    codecs::audio::{
        AudioCodecParameters,
        well_known::{
            CODEC_ID_PCM_F32LE, CODEC_ID_PCM_F64LE, CODEC_ID_PCM_S16LE, CODEC_ID_PCM_S24LE,
            CODEC_ID_PCM_S32LE, CODEC_ID_PCM_U8,
        },
    },
};

/// Common WAV packets can stay interleaved all the way to the output.
pub(super) struct InterleavedPcm {
    channels: usize,
    encoding: Encoding,
}

enum Encoding {
    U8,
    S16,
    S24,
    S32,
    F32,
    F64,
}

impl InterleavedPcm {
    pub(super) fn new(params: &AudioCodecParameters) -> Option<Self> {
        let channels = params.channels.as_ref()?.count();
        let (encoding, width) = match params.codec {
            CODEC_ID_PCM_U8 => (Encoding::U8, 8),
            CODEC_ID_PCM_S16LE => (Encoding::S16, 16),
            CODEC_ID_PCM_S24LE => (Encoding::S24, 24),
            CODEC_ID_PCM_S32LE => (Encoding::S32, 32),
            CODEC_ID_PCM_F32LE => (Encoding::F32, 32),
            CODEC_ID_PCM_F64LE => (Encoding::F64, 64),
            _ => return None,
        };
        // Leave unusual packing and invalid bit depths to Symphonia's validator.
        if channels == 0
            || params.bits_per_sample.is_some_and(|b| b != width)
            || params.bits_per_coded_sample.is_some_and(|b| b != width)
        {
            return None;
        }
        Some(Self { channels, encoding })
    }

    pub(super) fn append(&self, bytes: &[u8], out: &mut Vec<f32>) {
        let ch = self.channels;
        match self.encoding {
            Encoding::U8 => unpack(bytes, ch, out, |[s]| f32::from_sample(s)),
            Encoding::S16 => unpack(bytes, ch, out, |s| f32::from_sample(i16::from_le_bytes(s))),
            // Align to the high bits of a signed 32-bit sample, preserving the sign.
            Encoding::S24 => unpack(bytes, ch, out, |[a, b, c]| {
                f32::from_sample(i32::from_le_bytes([0, a, b, c]))
            }),
            Encoding::S32 => unpack(bytes, ch, out, |s| f32::from_sample(i32::from_le_bytes(s))),
            Encoding::F32 => unpack(bytes, ch, out, f32::from_le_bytes),
            Encoding::F64 => unpack(bytes, ch, out, |s| f64::from_le_bytes(s) as f32),
        }
    }
}

fn unpack<const N: usize>(
    bytes: &[u8],
    channels: usize,
    out: &mut Vec<f32>,
    convert: impl Fn([u8; N]) -> f32,
) {
    let (samples, _) = bytes.as_chunks::<N>();
    if channels <= 2 {
        // A file cut mid-frame must never swap the left and right channels.
        let complete = samples.len() / channels * channels;
        out.extend(samples[..complete].iter().copied().map(convert));
    } else {
        out.extend(
            samples
                .chunks_exact(channels)
                .flat_map(|frame| [convert(frame[0]), convert(frame[1])]),
        );
    }
}

/// Convert only the planes and frames we'll play.
pub(super) fn append_audio(out: &mut Vec<f32>, audio: GenericAudioSlice<'_>, channels: usize) {
    use GenericAudioSlice::*;
    match audio {
        U8(s) => append_planes(out, s, channels),
        U16(s) => append_planes(out, s, channels),
        U24(s) => append_planes(out, s, channels),
        U32(s) => append_planes(out, s, channels),
        S8(s) => append_planes(out, s, channels),
        S16(s) => append_planes(out, s, channels),
        S24(s) => append_planes(out, s, channels),
        S32(s) => append_planes(out, s, channels),
        F32(s) => append_planes(out, s, channels),
        F64(s) => append_planes(out, s, channels),
    }
}

fn append_planes<S: Sample>(out: &mut Vec<f32>, audio: AudioSlice<'_, S>, channels: usize)
where
    f32: FromSample<S>,
{
    let mut planes = audio.iter_planes();
    let Some(first) = planes.next() else { return };
    if channels == 2 {
        // A stereo track can still contain a mono packet.
        let right = planes.next().unwrap_or(first);
        out.extend(
            first
                .iter()
                .zip(right)
                .flat_map(|(&l, &r)| [f32::from_sample(l), f32::from_sample(r)]),
        );
    } else {
        let start = out.len();
        out.extend(first.iter().copied().map(f32::from_sample));
        if audio.num_planes() > 1 {
            let mono = &mut out[start..];
            for plane in planes {
                for (sum, &sample) in mono.iter_mut().zip(plane) {
                    *sum += f32::from_sample(sample);
                }
            }
            let scale = 1.0 / audio.num_planes() as f32;
            for sample in mono {
                *sample *= scale;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use symphonia::core::{
        audio::{AudioBuffer, AudioMut, AudioSpec, Channels},
        codecs::audio::AudioDecoderOptions,
        packet::Packet,
        units::{Duration, Timestamp},
    };

    #[test]
    fn interleaved_and_planar_paths_match_symphonia_including_partial_frames() {
        for (codec, width) in [
            (CODEC_ID_PCM_U8, 1),
            (CODEC_ID_PCM_S16LE, 2),
            (CODEC_ID_PCM_S24LE, 3),
            (CODEC_ID_PCM_S32LE, 4),
            (CODEC_ID_PCM_F32LE, 4),
            (CODEC_ID_PCM_F64LE, 8),
        ] {
            for channels in [1, 2, 6] {
                let mut params = AudioCodecParameters::new();
                params
                    .for_codec(codec)
                    .with_sample_rate(48_000)
                    .with_channels(Channels::Discrete(channels as u16));
                let pcm = InterleavedPcm::new(&params).unwrap();
                let mut reference = symphonia::default::get_codecs()
                    .make_audio_decoder(&params, &AudioDecoderOptions::default())
                    .unwrap();
                let stride = channels * width;
                let data: Vec<u8> = (0..(258 * stride))
                    .map(|i| (i * 113 + i / 5) as u8)
                    .collect();
                for missing in 0..stride {
                    let packet = Packet::new(
                        0,
                        Timestamp::ZERO,
                        Duration::new(257),
                        &data[..data.len() - missing],
                    );
                    let decoded = reference.decode(&packet).unwrap();
                    let mut all = Vec::new();
                    decoded.copy_to_vec_interleaved::<f32>(&mut all);
                    let expected: Vec<_> = all
                        .chunks_exact(channels)
                        .flat_map(|frame| &frame[..channels.min(2)])
                        .map(|s| s.to_bits())
                        .collect();
                    let mut direct = vec![0.25];
                    pcm.append(&packet.data, &mut direct);
                    let mut planar = vec![0.25];
                    append_audio(&mut planar, decoded.slice(..), channels.min(2));
                    for result in [&direct, &planar] {
                        assert_eq!(result[0], 0.25);
                        assert!(
                            result[1..]
                                .iter()
                                .map(|s| s.to_bits())
                                .eq(expected.iter().copied()),
                            "{codec:?}, {channels} channels, {missing} missing bytes"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn remaps_only_the_requested_frames_and_keeps_the_prefix() {
        let mut mono = AudioBuffer::new(AudioSpec::new(48_000, Channels::Discrete(1)), 4);
        mono.render_uninit(None);
        mono.plane_mut(0)
            .unwrap()
            .copy_from_slice(&[0.0, 0.5, 1.0, -1.0]);
        let mut out = vec![0.25];
        append_audio(&mut out, GenericAudioSlice::F32(mono.slice(1..3)), 2);
        assert_eq!(out, [0.25, 0.5, 0.5, 1.0, 1.0]);

        let mut stereo = AudioBuffer::new(AudioSpec::new(48_000, Channels::Discrete(2)), 2);
        stereo.render_uninit(None);
        stereo.plane_mut(0).unwrap().copy_from_slice(&[0.25, 0.75]);
        stereo.plane_mut(1).unwrap().copy_from_slice(&[0.5, -0.5]);
        out.truncate(1);
        append_audio(&mut out, GenericAudioSlice::F32(stereo.slice(..)), 1);
        assert_eq!(out, [0.25, 0.375, 0.125]);
    }

    #[test]
    fn unsupported_packing_and_channel_counts_use_the_codec_validator() {
        let mut params = AudioCodecParameters::new();
        params.for_codec(CODEC_ID_PCM_S24LE);
        assert!(InterleavedPcm::new(&params).is_none());
        params.with_channels(Channels::Discrete(0));
        assert!(InterleavedPcm::new(&params).is_none());
        params
            .with_channels(Channels::Discrete(2))
            .with_bits_per_sample(32);
        assert!(InterleavedPcm::new(&params).is_none());
        params
            .with_bits_per_sample(24)
            .with_bits_per_coded_sample(20);
        assert!(InterleavedPcm::new(&params).is_none());
    }
}
