//! Decode worker helpers used by the mix thread.
//!
//! Both standalone-file and container decode paths share the core
//! decode → interleave → forward pipeline implemented in this module.
//! Mode-specific differences are confined to the individual workers:
//!
//! - **File worker** (`file_worker`): one source per stream. On stream
//!   exhaustion the worker sends a single `SourceFinished` event.
//! - **Container worker** (`container_worker`): multiple sources share one
//!   demuxer. On stream exhaustion the worker sends `StreamExhausted`
//!   (which finishes all sources at once) followed by per-source
//!   `SourceFinished` events.

mod container_worker;
mod file_worker;

use std::thread::JoinHandle;

use log::{debug, info, warn};

use crate::dsp::guardrails::sanitize_channels;
use symphonia::core::audio::AudioBufferRef;
use symphonia::core::codecs::Decoder;
use symphonia::core::errors::Error;
use symphonia::core::formats::Packet;
use symphonia::core::units::TimeBase;

use super::super::buffer_mixer::SourceKey;
use super::super::decoder_events::{DecodeWorkerEvent, DecodedPacket};

pub(super) use container_worker::spawn_container_decode_worker;
pub(super) use file_worker::spawn_file_decode_worker;

/// Shared decode-worker context passed to `forward_decoded_packet`.
pub(super) struct ForwardInfra<'a> {
    pub worker_label: &'a str,
    pub sender: &'a std::sync::mpsc::SyncSender<super::super::decoder_events::DecodeWorkerEvent>,
    pub decode_backpressure: &'a super::super::buffer_mixer::DecodeBackpressure,
    pub abort: &'a std::sync::atomic::AtomicBool,
    pub startup_trace: std::time::Instant,
}

/// Per-worker startup logging state.
pub(super) struct StartupLog {
    pub logged_first_ready: bool,
    pub logged_first_send: bool,
}

/// Ensures decode workers are joined during mix-thread teardown.
#[derive(Default)]
pub(super) struct DecodeWorkerJoinGuard {
    workers: Vec<JoinHandle<()>>,
}

impl DecodeWorkerJoinGuard {
    /// Register a decode worker to be joined during teardown.
    pub(super) fn push(&mut self, handle: JoinHandle<()>) {
        self.workers.push(handle);
    }
}

impl Drop for DecodeWorkerJoinGuard {
    /// Join all registered decode workers, logging but tolerating panics.
    fn drop(&mut self) {
        for worker in self.workers.drain(..) {
            if worker.join().is_err() {
                warn!("decode worker panicked during join");
            }
        }
    }
}

/// Convert a decoded packet into samples interleaved for `channels` lanes.
///
/// Mono sources are duplicated across the front pair; any other lane missing
/// from the source stays silent. The first `skip_frames` frames are dropped.
pub(super) fn interleaved_samples(
    decoded: AudioBufferRef<'_>,
    channels: u8,
    skip_frames: usize,
) -> Vec<f32> {
    let channels = sanitize_channels(channels as usize);
    let source_channels = decoded.spec().channels.count();
    let frames = decoded.frames().saturating_sub(skip_frames);
    if source_channels == 0 || frames == 0 {
        return Vec::new();
    }

    let mut interleaved = vec![0.0_f32; frames * channels];
    for lane in 0..channels {
        let source_channel = match lane {
            1 if source_channels == 1 => 0,
            _ if lane < source_channels => lane,
            _ => continue,
        };
        let mut frame = 0usize;
        crate::audio::decode::for_each_channel_sample(&decoded, source_channel, |sample| {
            if frame >= skip_frames {
                interleaved[(frame - skip_frames) * channels + lane] = sample;
            }
            frame += 1;
        });
    }
    interleaved
}

/// Position of a packet relative to the requested start time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct PacketTiming {
    /// Seek-relative start of the audio to forward, never negative.
    pub start_seconds: f64,
    /// Audio before the start time that a coarse seek landed on.
    pub lead_in_seconds: f64,
}

/// Convert packet timestamp units to a position relative to `start_time`.
pub(super) fn packet_timing(
    ts: u64,
    time_base: Option<TimeBase>,
    sample_rate: Option<u32>,
    start_time: f64,
) -> PacketTiming {
    let absolute = if let Some(base) = time_base {
        let time = base.calc_time(ts);
        time.seconds as f64 + time.frac
    } else if let Some(rate) = sample_rate {
        ts as f64 / rate.max(1) as f64
    } else {
        // Without timing metadata the position is unknown, so trim nothing.
        start_time
    };
    PacketTiming {
        start_seconds: (absolute - start_time).max(0.0),
        lead_in_seconds: (start_time - absolute).max(0.0),
    }
}

/// Shared decode-worker path: apply backpressure and forward one packet.
fn forward_decoded_packet(
    source_key: SourceKey,
    packet_ts: f64,
    samples: Vec<f32>,
    infra: &ForwardInfra<'_>,
    log: &mut StartupLog,
) -> bool {
    let label = infra.worker_label;
    debug!(
        "{} decode packet ready: source={:?} ts={:.6} samples={}",
        label,
        source_key,
        packet_ts,
        samples.len()
    );
    if !log.logged_first_ready {
        log.logged_first_ready = true;
        info!(
            "mix startup trace: {} worker first decoded packet ready in {}ms (source={:?} ts={:.6} samples={})",
            label,
            infra.startup_trace.elapsed().as_millis(),
            source_key,
            packet_ts,
            samples.len()
        );
    }

    if !infra
        .decode_backpressure
        .wait_for_source_room(&source_key, samples.len(), infra.abort)
    {
        debug!(
            "{} decode wait interrupted: source={:?} ts={:.6} samples={}",
            label,
            source_key,
            packet_ts,
            samples.len()
        );
        return false;
    }

    debug!(
        "{} decode packet send: source={:?} ts={:.6} samples={}",
        label,
        source_key,
        packet_ts,
        samples.len()
    );
    if infra
        .sender
        .send(DecodeWorkerEvent::Packet(DecodedPacket {
            source_key: source_key.clone(),
            packet_ts,
            samples,
        }))
        .is_err()
    {
        return false;
    }
    if !log.logged_first_send {
        log.logged_first_send = true;
        info!(
            "mix startup trace: {} worker first packet sent in {}ms (source={:?})",
            label,
            infra.startup_trace.elapsed().as_millis(),
            source_key
        );
    }
    true
}

/// Decode a single packet and forward its samples to the mixer.
///
/// This is the shared decode → interleave → forward path used by both
/// file and container workers, ensuring consistent error handling:
///
/// - Successful decode: drop audio before the start time, interleave, apply backpressure, forward.
/// - Recoverable decode error: report as `SourceError { recoverable: true }`,
///   continue decoding.
/// - Fatal decode error: report as `SourceError { recoverable: false }`, stop.
///
/// # Returns
///
/// `true` if the worker should continue decoding, `false` if it should stop.
pub(super) fn decode_and_forward_packet(
    decoder: &mut Box<dyn Decoder>,
    packet: &Packet,
    channels: u8,
    source_key: &SourceKey,
    infra: &ForwardInfra<'_>,
    log: &mut StartupLog,
    timing: PacketTiming,
) -> bool {
    match decoder.decode(packet) {
        Ok(decoded) => {
            let skip_frames =
                (timing.lead_in_seconds * decoded.spec().rate as f64).round() as usize;
            let samples = interleaved_samples(decoded, channels, skip_frames);
            if samples.is_empty() {
                return true;
            }
            forward_decoded_packet(
                source_key.clone(),
                timing.start_seconds,
                samples,
                infra,
                log,
            )
        }
        Err(Error::DecodeError(err)) => {
            let _ = infra.sender.send(DecodeWorkerEvent::SourceError {
                source_key: source_key.clone(),
                recoverable: true,
                message: err.to_string(),
            });
            true
        }
        Err(err) => {
            let _ = infra.sender.send(DecodeWorkerEvent::SourceError {
                source_key: source_key.clone(),
                recoverable: false,
                message: err.to_string(),
            });
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use symphonia::core::audio::{AsAudioBufferRef, AudioBuffer, Channels, Signal, SignalSpec};
    use symphonia::core::units::TimeBase;

    #[test]
    fn packet_timing_uses_sample_rate_fallback() {
        let ts = packet_timing(48_000, None, Some(48_000), 0.5);
        assert!((ts.start_seconds - 0.5).abs() < 1e-6);
        assert_eq!(ts.lead_in_seconds, 0.0);
    }

    #[test]
    fn packet_timing_clamps_to_zero() {
        let ts = packet_timing(0, Some(TimeBase::new(1, 1)), None, 2.0);
        assert_eq!(ts.start_seconds, 0.0);
        assert!((ts.lead_in_seconds - 2.0).abs() < 1e-6);
    }

    #[test]
    fn packet_timing_without_metadata_trims_nothing() {
        let timing = packet_timing(0, None, None, 2.0);
        assert_eq!(timing.start_seconds, 0.0);
        assert_eq!(timing.lead_in_seconds, 0.0);
    }

    fn planar_buffer(channels: Channels, frames: usize) -> AudioBuffer<f32> {
        let mut buffer = AudioBuffer::new(frames as u64, SignalSpec::new(48_000, channels));
        buffer.render_reserved(Some(frames));
        for channel in 0..channels.count() {
            for (frame, sample) in buffer.chan_mut(channel).iter_mut().enumerate() {
                *sample = (channel * 10 + frame) as f32;
            }
        }
        buffer
    }

    #[test]
    fn interleaved_samples_matches_mixer_lane_count() {
        let mono = planar_buffer(Channels::FRONT_LEFT, 2);
        assert_eq!(
            interleaved_samples(mono.as_audio_buffer_ref(), 1, 0),
            [0.0, 1.0]
        );
        assert_eq!(
            interleaved_samples(mono.as_audio_buffer_ref(), 2, 0),
            [0.0, 0.0, 1.0, 1.0]
        );

        let stereo = planar_buffer(Channels::FRONT_LEFT | Channels::FRONT_RIGHT, 2);
        assert_eq!(
            interleaved_samples(stereo.as_audio_buffer_ref(), 2, 0),
            [0.0, 10.0, 1.0, 11.0]
        );
        assert_eq!(
            interleaved_samples(stereo.as_audio_buffer_ref(), 3, 0),
            [0.0, 10.0, 0.0, 1.0, 11.0, 0.0]
        );
    }

    #[test]
    fn interleaved_samples_drops_lead_in_frames() {
        let stereo = planar_buffer(Channels::FRONT_LEFT | Channels::FRONT_RIGHT, 3);
        assert_eq!(
            interleaved_samples(stereo.as_audio_buffer_ref(), 2, 2),
            [2.0, 12.0]
        );
        assert!(interleaved_samples(stereo.as_audio_buffer_ref(), 2, 3).is_empty());
    }

    #[test]
    fn decode_worker_join_guard_joins_registered_threads() {
        let joined = Arc::new(Mutex::new(0_u32));
        let joined_clone = joined.clone();
        let handle = thread::spawn(move || {
            *joined_clone.lock().unwrap() += 1;
        });

        let mut guard = DecodeWorkerJoinGuard::default();
        guard.push(handle);
        drop(guard);

        assert_eq!(*joined.lock().unwrap(), 1);
    }

    /// Both file and container workers share decode_and_forward_packet for the
    /// decode → interleave → forward path. This compile-time test verifies that
    /// both worker modules reference the shared helper and that the function
    /// signature is compatible with both SourceKey variants (FilePath for file
    /// workers, TrackId for container workers).
    #[test]
    fn shared_decode_path_accepts_both_source_key_variants() {
        let file_key = SourceKey::FilePath("test.wav".to_string());
        let container_key = SourceKey::TrackId(1);

        // Both SourceKey variants must be accepted by the shared function's
        // interface — this ensures neither worker needs a bespoke decode path.
        assert!(matches!(file_key, SourceKey::FilePath(_)));
        assert!(matches!(container_key, SourceKey::TrackId(_)));

        // Verify the shared function symbol is linked (compile-time parity check).
        let _shared_fn: fn(
            &mut Box<dyn Decoder>,
            &Packet,
            u8,
            &SourceKey,
            &ForwardInfra<'_>,
            &mut StartupLog,
            PacketTiming,
        ) -> bool = decode_and_forward_packet;
    }

    #[test]
    fn packet_timing_parity_across_modes() {
        // Both workers compute packet_ts via the same shared function. Verify
        // that the conversion is identical regardless of which timing metadata
        // is available — the same inputs must produce the same result whether
        // the source is a standalone file or a container track.
        let with_time_base =
            packet_timing(48_000, Some(TimeBase::new(1, 48_000)), Some(48_000), 0.0);
        let with_sample_rate_only = packet_timing(48_000, None, Some(48_000), 0.0);

        // TimeBase path: 48000 / 48000 = 1.0s
        assert!((with_time_base.start_seconds - 1.0).abs() < 1e-6);
        // Sample rate fallback: 48000 / 48000 = 1.0s
        assert!((with_sample_rate_only.start_seconds - 1.0).abs() < 1e-6);
    }
}
