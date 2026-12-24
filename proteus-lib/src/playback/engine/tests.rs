//! End-to-end engine tests: decode real files and check the mixed output.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rodio::Source;

use super::{DspChainMetrics, PlaybackBufferSettings, PlayerEngine, PlayerEngineConfig};
use crate::container::prot::{PathsTrack, Prot};
use crate::playback::effect_meter::EffectMeter;

const SAMPLE_RATE: u32 = 48_000;

/// Temporary WAV whose left/right lanes count frames up and down.
struct RampWav(PathBuf);

impl RampWav {
    fn new(name: &str, channels: u16, frames: usize) -> Self {
        let path =
            std::env::temp_dir().join(format!("proteus-engine-{}-{name}.wav", std::process::id()));
        std::fs::write(&path, ramp_wav_bytes(channels, frames)).expect("write test wav");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for RampWav {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn ramp_value(frame: usize) -> i16 {
    (frame % 30_000) as i16
}

fn ramp_wav_bytes(channels: u16, frames: usize) -> Vec<u8> {
    let data_len = (frames * channels as usize * 2) as u32;
    let mut bytes = Vec::with_capacity(44 + data_len as usize);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16_u32.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&channels.to_le_bytes());
    bytes.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    bytes.extend_from_slice(&(SAMPLE_RATE * channels as u32 * 2).to_le_bytes());
    bytes.extend_from_slice(&(channels * 2).to_le_bytes());
    bytes.extend_from_slice(&16_u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_len.to_le_bytes());
    for frame in 0..frames {
        for channel in 0..channels {
            let sign = if channel == 0 { 1 } else { -1 };
            bytes.extend_from_slice(&(ramp_value(frame) * sign).to_le_bytes());
        }
    }
    bytes
}

/// Mix `files` from `start_time` and return `(channels, interleaved samples)`.
fn mix_files(files: &[&RampWav], start_time: f64) -> (u16, Vec<f32>) {
    let tracks = files
        .iter()
        .map(|file| PathsTrack::new_from_file_paths(vec![file.path().display().to_string()]))
        .collect();
    let mut engine = PlayerEngine::new(
        Arc::new(Mutex::new(Prot::new_from_file_paths(tracks))),
        PlayerEngineConfig {
            abort_option: None,
            start_time,
            buffer_settings: Arc::new(Mutex::new(PlaybackBufferSettings::new(20.0))),
            effects: Arc::new(Mutex::new(Vec::new())),
            dsp_metrics: Arc::new(Mutex::new(DspChainMetrics::default())),
            effects_reset: Arc::default(),
            effect_meter: Arc::new(EffectMeter::new()),
            inline_effects_update: Arc::default(),
            inline_track_mix_updates: Arc::default(),
            effect_settings_commands: Arc::default(),
        },
    );

    let mut channels = 0;
    let mut samples = Vec::new();
    for (buffer, _seconds) in engine.start_receiver() {
        channels = buffer.channels();
        samples.extend(buffer);
    }
    (channels, samples)
}

fn assert_ramp_from(samples: &[f32], channels: usize, first_frame: usize) {
    for (index, frame) in samples.chunks(channels).enumerate() {
        let expected = ramp_value(first_frame + index) as f32 / 32_768.0;
        assert!(
            (frame[0] - expected).abs() < 1e-4,
            "frame {index}: got {}, expected {expected}",
            frame[0]
        );
    }
}

#[test]
fn stereo_file_is_mixed_unchanged() {
    let file = RampWav::new("stereo", 2, 20_000);
    let (channels, samples) = mix_files(&[&file], 0.0);
    assert_eq!(channels, 2);
    assert_eq!(samples.len(), 20_000 * 2);
    assert_ramp_from(&samples, 2, 0);
}

#[test]
fn mono_file_keeps_its_length() {
    let file = RampWav::new("mono", 1, 20_000);
    let (channels, samples) = mix_files(&[&file], 0.0);
    assert_eq!(channels, 1);
    assert_eq!(samples.len(), 20_000);
    assert_ramp_from(&samples, 1, 0);
}

#[test]
fn seek_starts_exactly_at_the_requested_time() {
    let file = RampWav::new("seek", 2, 48_000);
    let (_, samples) = mix_files(&[&file], 0.51);
    let first_frame = (0.51 * SAMPLE_RATE as f64).round() as usize;
    assert_eq!(samples.len(), (48_000 - first_frame) * 2);
    assert_ramp_from(&samples, 2, first_frame);
}

#[test]
fn track_shorter_than_the_seek_position_stays_silent() {
    let long = RampWav::new("long", 2, 48_000);
    let short = RampWav::new("short", 2, 9_600);
    let (_, samples) = mix_files(&[&long, &short], 0.5);
    let halved: Vec<f32> = samples.iter().map(|sample| sample * 2.0).collect();
    assert_eq!(halved.len(), 24_000 * 2);
    assert_ramp_from(&halved, 2, 24_000);
}
