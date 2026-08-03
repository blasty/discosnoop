//! Mix every speaker in a tick down to one Opus stream.
//!
//! songbird hands us a `VoiceTick` every 20 ms with decoded PCM for *all* speaking
//! users at once, so that tick is our clock — we never schedule anything ourselves.
//! Sum the speakers, encode once, publish. One encode per 20 ms regardless of how
//! many people are shouting.

use anyhow::{Context, Result};
use bytes::Bytes;
use opus2::{Application, Channels, Encoder};

/// Samples per channel in one 20 ms frame at 48 kHz.
pub const FRAME: usize = 960;
/// Interleaved stereo samples in one frame.
pub const FRAME_STEREO: usize = FRAME * 2;

const SAMPLE_RATE: u32 = 48_000;
/// Generous ceiling for one encoded frame; libopus never exceeds this at our bitrate.
const MAX_PACKET: usize = 4000;

/// Sum speakers into one interleaved stereo frame.
///
/// Inputs shorter than a full frame are zero-padded, longer ones truncated: a lost
/// packet can leave songbird with a partial buffer, and the output frame length is a
/// hard contract with the encoder.
///
// ponytail: saturating sum, no limiter — add AGC if loud rooms clip audibly.
pub fn mix<'a>(speakers: impl Iterator<Item = &'a [i16]>) -> Vec<i16> {
    let mut out = vec![0i16; FRAME_STEREO];
    for pcm in speakers {
        for (o, s) in out.iter_mut().zip(pcm.iter().take(FRAME_STEREO)) {
            *o = o.saturating_add(*s);
        }
    }
    out
}

/// Stereo 48 kHz Opus encoder, one per live room.
pub struct Broadcaster {
    encoder: Encoder,
    buf: Vec<u8>,
}

impl Broadcaster {
    pub fn new() -> Result<Self> {
        // Application::Audio, not Voip: Voip applies speech-shaped noise suppression
        // that mangles the music and game audio people inevitably scream over.
        let encoder = Encoder::new(SAMPLE_RATE, Channels::Stereo, Application::Audio)
            .context("creating opus encoder")?;
        Ok(Self {
            encoder,
            buf: vec![0u8; MAX_PACKET],
        })
    }

    /// Encode one already-mixed frame. `pcm` must be exactly [`FRAME_STEREO`] long.
    pub fn encode(&mut self, pcm: &[i16]) -> Result<Bytes> {
        debug_assert_eq!(pcm.len(), FRAME_STEREO);
        let n = self
            .encoder
            .encode(pcm, &mut self.buf)
            .context("encoding opus frame")?;
        Ok(Bytes::copy_from_slice(&self.buf[..n]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mix_saturates_instead_of_wrapping() {
        // Two full-scale speakers must clamp, not wrap to -2. Wrapping here is the
        // difference between loud audio and a chainsaw.
        let loud = vec![i16::MAX; FRAME_STEREO];
        let mixed = mix([loud.as_slice(), loud.as_slice()].into_iter());
        assert_eq!(mixed[0], i16::MAX);
        assert_eq!(mixed[FRAME_STEREO - 1], i16::MAX);

        let quiet = vec![i16::MIN; FRAME_STEREO];
        let mixed = mix([quiet.as_slice(), quiet.as_slice()].into_iter());
        assert_eq!(mixed[0], i16::MIN);
    }

    #[test]
    fn mix_pads_short_and_truncates_long_inputs() {
        let short = vec![100i16; 10];
        let mixed = mix([short.as_slice()].into_iter());
        assert_eq!(mixed.len(), FRAME_STEREO);
        assert_eq!(mixed[0], 100);
        assert_eq!(mixed[10], 0, "tail must be silence, not garbage");

        let long = vec![100i16; FRAME_STEREO * 2];
        assert_eq!(mix([long.as_slice()].into_iter()).len(), FRAME_STEREO);
    }

    #[test]
    fn mix_of_nothing_is_a_full_silent_frame() {
        // Silence still has to produce a frame — skipping ticks would break the
        // 20 ms cadence the player depends on for timing.
        let mixed = mix(std::iter::empty());
        assert_eq!(mixed.len(), FRAME_STEREO);
        assert!(mixed.iter().all(|&s| s == 0));
    }

    #[test]
    fn encodes_a_frame() {
        let mut b = Broadcaster::new().unwrap();
        // A 440 Hz-ish sawtooth, so we're not just encoding digital silence.
        let pcm: Vec<i16> = (0..FRAME_STEREO)
            .map(|i| ((i % 109) as i16 - 54) * 300)
            .collect();
        let frame = b.encode(&pcm).unwrap();
        assert!(!frame.is_empty());
        assert!(frame.len() < MAX_PACKET);

        // Round-trip: it must decode back to exactly one 20 ms stereo frame, or the
        // player's fixed-cadence assumption is wrong.
        let mut dec = opus2::Decoder::new(SAMPLE_RATE, Channels::Stereo).unwrap();
        let mut out = vec![0i16; FRAME_STEREO];
        assert_eq!(dec.decode(&frame, &mut out, false).unwrap(), FRAME);
    }
}
