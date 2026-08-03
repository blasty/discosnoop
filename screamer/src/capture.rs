//! Microphone capture: cpal callbacks in, exact 20 ms stereo frames out.

use std::sync::mpsc::Sender;

use anyhow::{Context as _, Result, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

use crate::{FRAME_STEREO, SAMPLE_RATE};

/// Collects arbitrarily-sized cpal callback buffers into exact frames.
///
/// cpal hands over whatever the device's buffer size happens to be, which has no
/// relationship to 20 ms. Opus needs exactly 960 samples per channel, so the remainder
/// has to be carried between callbacks — losing or duplicating it is an audible click
/// every buffer.
pub struct Frames {
    buf: Vec<i16>,
    /// Duplicate mono input to stereo. Cheaper than resampling and needs no dependency.
    mono: bool,
}

impl Frames {
    pub fn new(mono: bool) -> Self {
        Self {
            buf: Vec::with_capacity(FRAME_STEREO * 2),
            mono,
        }
    }

    /// Feed one callback buffer; calls `emit` once per complete frame.
    pub fn push(&mut self, input: &[i16], mut emit: impl FnMut(Vec<i16>)) {
        if self.mono {
            self.buf.extend(input.iter().flat_map(|&s| [s, s]));
        } else {
            self.buf.extend_from_slice(input);
        }
        while self.buf.len() >= FRAME_STEREO {
            let rest = self.buf.split_off(FRAME_STEREO);
            emit(std::mem::replace(&mut self.buf, rest));
        }
    }
}

/// Pick an audio backend, preferring one that names devices usefully.
///
/// PulseAudio first: it reports "Built-in Audio Analog Stereo" where ALSA reports its
/// plugin definitions ("Rate Converter Plugin Using Speex Resampler"), which nobody can
/// choose a microphone from. It also covers PipeWire, whose pipewire-pulse server every
/// modern desktop runs. ALSA is the fallback for a machine with no sound server at all.
///
/// `want` overrides the choice by host name, for when the guess is wrong.
fn host(want: Option<&str>) -> Result<cpal::Host> {
    let ids = cpal::available_hosts();
    if let Some(want) = want {
        let id = ids
            .iter()
            .find(|id| id.name().eq_ignore_ascii_case(want))
            .with_context(|| {
                let names: Vec<_> = ids.iter().map(|i| i.name()).collect();
                format!("no such backend {want:?}; available: {}", names.join(", "))
            })?;
        return cpal::host_from_id(*id).context("opening backend");
    }
    // A host can exist in the build but have no server running, so prefer the first
    // that actually yields a device rather than the first that merely opens.
    let preferred = ids
        .iter()
        .find(|id| id.name().eq_ignore_ascii_case("pulseaudio"))
        .into_iter()
        .chain(ids.iter());
    for id in preferred {
        if let Ok(h) = cpal::host_from_id(*id)
            && h.default_input_device().is_some()
        {
            return Ok(h);
        }
    }
    // Nothing reported a device — hand back the platform default anyway, so the caller
    // fails with a real device error rather than a vague "no backend".
    Ok(cpal::default_host())
}

/// Open an input device and start feeding frames to `tx`.
///
/// The returned stream must stay alive — dropping it stops capture.
pub fn start(
    name: Option<&str>,
    backend: Option<&str>,
    tx: Sender<Vec<i16>>,
) -> Result<cpal::Stream> {
    let host = host(backend)?;
    println!("backend: {}", host.id().name());
    let device = match name {
        Some(want) => host
            .input_devices()?
            .find(|d| d.to_string() == want)
            .with_context(|| format!("no input device named {want:?} (try --list-devices)"))?,
        None => host
            .default_input_device()
            .context("no default input device (try --list-devices)")?,
    };
    println!("device: {device}");

    let config = pick_config(&device)?;
    let mono = config.channels() == 1;
    let mut frames = Frames::new(mono);
    let err = |e| eprintln!("capture error: {e}");

    // A failed send means the network is behind. Dropping is correct for live audio:
    // buffering to catch up adds latency that never comes back.
    let stream = match config.sample_format() {
        cpal::SampleFormat::I16 => device.build_input_stream(
            config.config(),
            move |data: &[i16], _| frames.push(data, |f| drop(tx.send(f))),
            err,
            None,
        ),
        // Most Linux inputs offer only F32, so this is the common path rather than a
        // fallback. Scaling to i16 is trivial; resampling is what we refuse to do.
        cpal::SampleFormat::F32 => {
            let mut scratch = Vec::new();
            device.build_input_stream(
                config.config(),
                move |data: &[f32], _| {
                    scratch.clear();
                    scratch.extend(
                        data.iter()
                            .map(|&s| (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16),
                    );
                    frames.push(&scratch, |f| drop(tx.send(f)));
                },
                err,
                None,
            )
        }
        other => bail!("unsupported sample format {other:?}"),
    }
    .context("opening input stream")?;
    stream.play().context("starting capture")?;
    Ok(stream)
}

/// Find a 48 kHz config, i16 or f32, mono or stereo.
///
/// No resampling on purpose: almost every device offers 48 kHz, and `rubato` plus drift
/// handling is the single largest piece of code this client could grow. Fail clearly
/// instead, and add it only if a real device ever refuses.
fn pick_config(device: &cpal::Device) -> Result<cpal::SupportedStreamConfig> {
    let mut best: Option<cpal::SupportedStreamConfig> = None;
    let ranges = device
        .supported_input_configs()
        .with_context(|| format!("{device} is not usable right now"))?;
    for range in ranges {
        if !matches!(
            range.sample_format(),
            cpal::SampleFormat::I16 | cpal::SampleFormat::F32
        ) {
            continue;
        }
        if range.min_sample_rate() > SAMPLE_RATE || range.max_sample_rate() < SAMPLE_RATE {
            continue;
        }
        let cfg = range.with_sample_rate(SAMPLE_RATE);
        // Prefer stereo; accept mono and duplicate it.
        if cfg.channels() == 2 {
            return Ok(cfg);
        }
        if cfg.channels() == 1 && best.is_none() {
            best = Some(cfg);
        }
    }
    best.with_context(|| {
        format!(
            "{device} cannot do 48 kHz input. screamer does not resample — \
             pick another device with --list-devices."
        )
    })
}

/// List the devices of one backend — the same one `start` would use, so what you see is
/// what `--device` will be matched against.
///
/// Dumping every backend at once buried the usable devices under ALSA's plugin list, so
/// the others are named on one line instead. `--backend` picks a different one.
pub fn list_devices(backend: Option<&str>) -> Result<()> {
    let h = host(backend)?;
    let chosen = h.id();
    println!("[{}]", chosen.name());

    let default = h.default_input_device().map(|d| d.to_string());
    let mut usable = 0;
    let mut unusable = 0;

    for device in h.input_devices().context("listing devices")? {
        let name = device.to_string();
        let star = if Some(&name) == default.as_ref() {
            " (default)"
        } else {
            ""
        };
        // Show the real reason: "no 48 kHz" and "device is busy or disconnected" look
        // identical from the outside and need completely different fixes.
        match pick_config(&device) {
            Ok(c) => {
                usable += 1;
                println!(
                    "  {name}{star} — 48kHz {}ch {:?}",
                    c.channels(),
                    c.sample_format()
                );
            }
            Err(e) => {
                unusable += 1;
                println!("  {name}{star} — unusable: {}", e.root_cause());
            }
        }
    }
    if usable + unusable == 0 {
        println!("  (none)");
    }

    let others: Vec<_> = cpal::available_hosts()
        .into_iter()
        .filter(|id| *id != chosen)
        .map(|id| id.name())
        .collect();
    if !others.is_empty() {
        println!("\nother backends: {} (--backend <name>)", others.join(", "));
    }

    if usable == 0 {
        bail!("no usable input device on {}", chosen.name());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn odd_buffers_produce_exact_frames_with_nothing_lost() {
        // cpal's buffer size has no relation to 20 ms, so the accumulator carries the
        // remainder. Losing or duplicating it is an audible click every callback.
        let mut f = Frames::new(false);
        let mut out = Vec::new();

        // 7 samples at a time until well past two frames.
        let mut n = 0i16;
        for _ in 0..(FRAME_STEREO * 2 / 7 + 2) {
            let chunk: Vec<i16> = (0..7)
                .map(|_| {
                    n = n.wrapping_add(1);
                    n
                })
                .collect();
            f.push(&chunk, |frame| out.push(frame));
        }

        assert!(out.len() >= 2, "should have emitted whole frames");
        assert!(out.iter().all(|fr| fr.len() == FRAME_STEREO));

        // The stream must be contiguous: 1,2,3,… with no gap or repeat at any boundary.
        let flat: Vec<i16> = out.concat();
        for (i, s) in flat.iter().enumerate() {
            assert_eq!(*s, (i as i16).wrapping_add(1), "sample {i} out of sequence");
        }
    }

    #[test]
    fn mono_is_duplicated_to_stereo() {
        let mut f = Frames::new(true);
        let mut out = Vec::new();
        f.push(&vec![5i16; FRAME_STEREO], |fr| out.push(fr));

        // Half as many input samples fill a whole stereo frame.
        assert_eq!(out.len(), 2);
        assert!(out[0].iter().all(|&s| s == 5));
    }

    #[test]
    fn an_exact_frame_emits_once_and_leaves_nothing_behind() {
        let mut f = Frames::new(false);
        let mut count = 0;
        f.push(&vec![1i16; FRAME_STEREO], |_| count += 1);
        assert_eq!(count, 1);
        assert!(f.buf.is_empty(), "no remainder to carry");
    }
}
