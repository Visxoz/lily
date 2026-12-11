//! Demuxes WebM or MP4 audio with Symphonia and decodes it to interleaved
//! f32 samples: AAC through Symphonia, Opus through libopus.

use super::{
    opus::{self, OpusDecoder},
    stretch::Stretch,
};
use symphonia::core::{
    codecs::audio::{
        AudioDecoder, AudioDecoderOptions,
        well_known::{CODEC_ID_AAC, CODEC_ID_OPUS},
    },
    errors::Error as SymphoniaError,
    formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType, probe::Hint},
    io::{MediaSource, MediaSourceStream},
    meta::{MetadataOptions, RawValue},
    units::Time,
};

/// Opus always decodes at 48 kHz.
const OPUS_RATE: u32 = 48_000;
/// Decoded and dropped ahead of an Opus seek's target, as a fresh decoder
/// takes this long to settle (RFC 7845's recommended pre-roll); the WebM
/// reader lands on the frame holding the target, with none.
const OPUS_PRE_ROLL_SECS: f64 = 0.08;

enum Codec {
    Symphonia {
        decoder: Box<dyn AudioDecoder>,
        buf: Vec<f32>,
        /// Real audio as packet timestamps `start..end`, past AAC's priming and
        /// padding, when the file states them; the AAC decoder never trims.
        keep: Option<(u64, u64)>,
    },
    Opus {
        decoder: OpusDecoder,
        buf: Vec<f32>,
        /// Samples still to drop: the encoder delay at the start, or a
        /// seek's pre-roll up to its target.
        pre_skip: usize,
    },
}

pub struct Decoder {
    format: Box<dyn FormatReader>,
    codec: Codec,
    track_id: u32,
    pub rate: u32,
    pub channels: usize,
    /// At a speed other than 1, what the decoded sound is stretched by.
    stretch: Option<Stretch>,
}

pub enum Decoded {
    Samples,
    EndOfStream,
}

impl Decoder {
    pub fn open(reader: impl MediaSource + 'static, mime: &str) -> Result<Self, String> {
        let mut hint = Hint::new();
        hint.mime_type(mime.split(';').next().unwrap_or(mime).trim());
        let mss = MediaSourceStream::new(Box::new(reader), Default::default());
        let mut format = symphonia::default::get_probe()
            .probe(
                &hint,
                mss,
                FormatOptions::default(),
                MetadataOptions::default(),
            )
            .map_err(|e| format!("unsupported stream: {e}"))?;

        let track = format
            .default_track(TrackType::Audio)
            .ok_or("stream has no audio track")?;
        let track_id = track.id;
        let (num_frames, delay, padding) = (track.num_frames, track.delay, track.padding);
        let params = track
            .codec_params
            .as_ref()
            .and_then(|p| p.audio())
            .ok_or("stream has no audio parameters")?
            .clone();
        let channels = params
            .channels
            .as_ref()
            .map_or(2, |c| c.count())
            .clamp(1, 2);

        let (codec, rate) = if params.codec == CODEC_ID_OPUS {
            let decoder = OpusDecoder::new(OPUS_RATE, channels)?;
            let pre_skip = params
                .extra_data
                .as_deref()
                .and_then(opus_pre_skip)
                .unwrap_or(0);
            let codec = Codec::Opus {
                decoder,
                buf: vec![0.0; opus::MAX_FRAME * channels],
                pre_skip,
            };
            (codec, OPUS_RATE)
        } else {
            let decoder = symphonia::default::get_codecs()
                .make_audio_decoder(&params, &AudioDecoderOptions::default())
                .map_err(|e| format!("unsupported codec: {e}"))?;
            let rate = params.sample_rate.ok_or("stream has no sample rate")?;
            // A file's own rate sizes buffers, so a crafted one could ask for gigabytes.
            if !(8_000..=384_000).contains(&rate) {
                return Err(format!("unsupported sample rate: {rate} Hz"));
            }
            // Only AAC: MP3 and Vorbis decoders trim themselves. `num_frames` is
            // only set when timestamps count frames.
            let keep = num_frames
                .filter(|_| params.codec == CODEC_ID_AAC)
                .and_then(|total| {
                    let stated = delay
                        .zip(padding)
                        .map(|(d, p)| (u64::from(d), u64::from(p)));
                    stated
                        .or_else(|| itunes_gap(&mut *format, total))
                        .and_then(|(delay, padding)| real_span(delay, padding, total))
                });
            (
                Codec::Symphonia {
                    decoder,
                    buf: Vec::new(),
                    keep,
                },
                rate,
            )
        };

        Ok(Self {
            format,
            codec,
            track_id,
            rate,
            channels,
            stretch: None,
        })
    }

    /// Plays at `speed` keeping the pitch, from what is decoded next.
    pub fn set_speed(&mut self, speed: f64) {
        self.stretch = (speed != 1.0).then(|| Stretch::new(speed, self.rate, self.channels));
    }

    /// Appends the next packet's sound to `out`, stretched to the speed, so
    /// there may be none yet; the stretch's last comes with `EndOfStream`.
    pub fn decode_next(&mut self, out: &mut Vec<f32>) -> Result<Decoded, String> {
        let Some(mut stretch) = self.stretch.take() else {
            return self.decode_packet(out);
        };
        let decoded = self.decode_packet(stretch.input());
        match decoded {
            Ok(Decoded::Samples) => stretch.run(out),
            Ok(Decoded::EndOfStream) => stretch.flush(out),
            Err(_) => {}
        }
        self.stretch = Some(stretch);
        decoded
    }

    fn decode_packet(&mut self, out: &mut Vec<f32>) -> Result<Decoded, String> {
        loop {
            let packet = match self.format.next_packet() {
                Ok(Some(packet)) => packet,
                Ok(None) => return Ok(Decoded::EndOfStream),
                Err(SymphoniaError::IoError(e))
                    if e.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    return Ok(Decoded::EndOfStream);
                }
                Err(e) => return Err(format!("demux failed: {e}")),
            };
            if packet.track_id != self.track_id {
                continue;
            }
            match &mut self.codec {
                Codec::Symphonia { decoder, buf, keep } => match decoder.decode(&packet) {
                    Ok(decoded) => {
                        let channels = decoded.spec().channels().count().max(1);
                        decoded.copy_to_vec_interleaved::<f32>(buf);
                        let frames = buf.len() / channels;
                        // A packet that decodes to other than its stated length stays whole.
                        let (from, to) = keep
                            .filter(|_| frames as u64 == packet.dur.get())
                            .map_or((0, frames), |(start, end)| {
                                kept(packet.pts.get(), frames, start, end)
                            });
                        push_channels(
                            out,
                            &buf[from * channels..to * channels],
                            channels,
                            self.channels,
                        );
                    }
                    Err(SymphoniaError::DecodeError(e)) => {
                        log::debug!("skipped undecodable packet: {e}");
                        continue;
                    }
                    Err(e) => return Err(format!("decode failed: {e}")),
                },
                Codec::Opus {
                    decoder,
                    buf,
                    pre_skip,
                } => match decoder.decode(&packet.data, buf) {
                    Ok(frames) => {
                        let skip = (*pre_skip).min(frames);
                        *pre_skip -= skip;
                        // End padding (Ogg's, or WebM's via the patched demuxer), in
                        // 48 kHz frames like every Opus length.
                        let end = frames
                            .saturating_sub(packet.trim_end.get() as usize)
                            .max(skip);
                        out.extend_from_slice(&buf[skip * self.channels..end * self.channels]);
                    }
                    Err(e) => {
                        log::debug!("skipped undecodable Opus packet: {e}");
                        continue;
                    }
                },
            }
            return Ok(Decoded::Samples);
        }
    }

    /// Seeks to `secs` and returns the position actually reached.
    pub fn seek(&mut self, secs: f64) -> Result<f64, String> {
        let secs = secs.max(0.0);
        // Trimmed priming moves song time this far behind the file's timestamps.
        let lead = match self.codec {
            Codec::Symphonia {
                keep: Some((start, _)),
                ..
            } => start as f64 / f64::from(self.rate),
            _ => 0.0,
        };
        let target = match self.codec {
            Codec::Opus { .. } => (secs - OPUS_PRE_ROLL_SECS).max(0.0),
            Codec::Symphonia { .. } => secs + lead,
        };
        let time = Time::try_from_secs_f64(target).ok_or("invalid seek time")?;
        let seeked = self
            .format
            .seek(
                SeekMode::Coarse,
                SeekTo::Time {
                    time,
                    track_id: Some(self.track_id),
                },
            )
            .map_err(|e| format!("seek failed: {e}"))?;
        let reached = self
            .format
            .tracks()
            .iter()
            .find(|t| t.id == self.track_id)
            .and_then(|t| t.time_base)
            .and_then(|tb| tb.calc_time(seeked.actual_ts))
            .map_or(target, |t| t.as_secs_f64());
        if let Some(stretch) = &mut self.stretch {
            stretch.reset();
        }
        match &mut self.codec {
            Codec::Symphonia { decoder, .. } => {
                decoder.reset();
                Ok((reached - lead).max(0.0))
            }
            Codec::Opus {
                decoder, pre_skip, ..
            } => {
                decoder.reset()?;
                // Up to the target, which near the start drops the encoder
                // delay too, as the first frame's time is before zero.
                *pre_skip = ((secs - reached).max(0.0) * f64::from(OPUS_RATE)).round() as usize;
                Ok(secs.max(reached))
            }
        }
    }
}

fn opus_pre_skip(head: &[u8]) -> Option<usize> {
    if head.len() < 12 || &head[..8] != b"OpusHead" {
        return None;
    }
    Some(u16::from_le_bytes([head[10], head[11]]) as usize)
}

/// `start..end` past `delay` priming and `padding` frames of `total`, if that leaves any.
fn real_span(delay: u64, padding: u64, total: u64) -> Option<(u64, u64)> {
    let end = total.checked_sub(padding)?;
    (delay < end).then_some((delay, end))
}

/// iTunes' gapless tag (`iTunSMPB`: delay, padding and length in hex), trusted only
/// when its three parts add up to the track's length.
fn itunes_gap(format: &mut dyn FormatReader, total: u64) -> Option<(u64, u64)> {
    let mut metadata = format.metadata();
    loop {
        let smpb = metadata.current().and_then(|revision| {
            (revision.media.tags.iter())
                .chain(revision.per_track.iter().flat_map(|t| &t.metadata.tags))
                .find_map(|tag| match &tag.raw.value {
                    RawValue::String(s) if tag.raw.key.ends_with(":iTunSMPB") => Some(s.clone()),
                    _ => None,
                })
        });
        if let Some(smpb) = smpb {
            return parse_smpb(&smpb, total);
        }
        metadata.pop()?;
    }
}

fn parse_smpb(smpb: &str, total: u64) -> Option<(u64, u64)> {
    let mut fields = smpb
        .split_whitespace()
        .skip(1)
        .map(|f| u64::from_str_radix(f, 16).ok());
    let (delay, padding, length) = (fields.next()??, fields.next()??, fields.next()??);
    (delay.checked_add(padding)?.checked_add(length)? == total).then_some((delay, padding))
}

/// The frames of a packet at `pts` that fall inside `start..end`.
fn kept(pts: i64, frames: usize, start: u64, end: u64) -> (usize, usize) {
    let at = |edge: u64| (i128::from(edge) - i128::from(pts)).clamp(0, frames as i128) as usize;
    let from = at(start);
    (from, at(end).max(from))
}

/// Appends `samples` (interleaved, `from` channels) as `to` channels.
fn push_channels(out: &mut Vec<f32>, samples: &[f32], from: usize, to: usize) {
    if from == to {
        out.extend_from_slice(samples);
        return;
    }
    for frame in samples.chunks_exact(from.max(1)) {
        match to {
            1 => out.push(frame.iter().sum::<f32>() / from as f32),
            _ => {
                let left = frame[0];
                let right = *frame.get(1).unwrap_or(&left);
                out.extend_from_slice(&[left, right]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_opus_pre_skip() {
        let mut head = b"OpusHead".to_vec();
        head.extend_from_slice(&[1, 2, 0x38, 0x01, 0x80, 0xBB, 0, 0, 0, 0, 0]);
        assert_eq!(opus_pre_skip(&head), Some(312));
        assert_eq!(opus_pre_skip(b"OpusTags"), None);
    }

    #[test]
    fn trims_only_stated_aac_priming_and_padding() {
        // 2112 priming, 448 padding, 4_141_046 real frames, as iTunes writes it.
        let smpb = " 00000000 00000840 000001C0 00000000003F2FF6 00000000 00000000";
        let total = 2_112 + 448 + 4_141_046;
        assert_eq!(parse_smpb(smpb, total), Some((2_112, 448)));
        // Parts that don't add up to the track, or no tag at all, trim nothing.
        assert_eq!(parse_smpb(smpb, total + 1024), None);
        assert_eq!(parse_smpb(" 00000000 00000840", total), None);
        assert_eq!(real_span(2_112, 448, total), Some((2_112, total - 448)));
        assert_eq!(real_span(10, 10, 20), None);

        // Packets at 0, 1024, 2048 and the last, trimmed to 2112..end.
        let end = total - 448;
        assert_eq!(kept(0, 1_024, 2_112, end), (1_024, 1_024));
        assert_eq!(kept(1_024, 1_024, 2_112, end), (1_024, 1_024));
        assert_eq!(kept(2_048, 1_024, 2_112, end), (64, 1_024));
        assert_eq!(kept(4_096, 1_024, 2_112, end), (0, 1_024));
        let last = (total - 1_024) as i64;
        assert_eq!(kept(last, 1_024, 2_112, end), (0, 1_024 - 448));
    }

    #[test]
    fn a_damaged_flac_frame_loses_only_itself() {
        use crate::local::tests::{FLAC_BLOCK, FLAC_FRAME, FLAC_HEAD, flac};
        let samples: Vec<i16> = (0..4 * FLAC_BLOCK).map(|i| (i % 200) as i16).collect();
        let mut bytes = flac(&samples, &[]);
        // A sample in the second frame's body.
        bytes[FLAC_HEAD + FLAC_FRAME + 100] ^= 0x01;
        let mut decoder = Decoder::open(std::io::Cursor::new(bytes), "audio/flac").unwrap();
        let mut out = Vec::new();
        while let Decoded::Samples = decoder.decode_next(&mut out).unwrap() {}
        let heard: Vec<i16> = out.iter().map(|s| (s * 32_768.0).round() as i16).collect();
        // Only the damaged frame is lost, and those either side play as they were.
        let (before, after) = samples.split_at(2 * FLAC_BLOCK);
        assert_eq!(heard, [&before[..FLAC_BLOCK], after].concat());
    }

    #[test]
    fn remaps_channels() {
        let mut out = Vec::new();
        push_channels(&mut out, &[0.5, 1.0], 1, 2);
        assert_eq!(out, [0.5, 0.5, 1.0, 1.0]);

        out.clear();
        push_channels(&mut out, &[0.2, 0.4, 0.6, 0.8], 2, 1);
        assert!((out[0] - 0.3).abs() < 1e-6 && (out[1] - 0.7).abs() < 1e-6);
    }
}
