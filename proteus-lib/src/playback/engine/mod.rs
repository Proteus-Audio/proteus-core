//! Playback mixing engine and buffer coordination.

use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::{mpsc::Receiver, Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;

use rodio::buffer::SamplesBuffer;

use log::warn;

use crate::container::prot::Prot;
use crate::playback::effect_meter::EffectMeter;
use crate::playback::mutex_policy::{lock_invariant, lock_recoverable};

mod mix;
pub(crate) mod premix;
mod state;

pub use state::{DspChainMetrics, PlaybackBufferSettings};

pub use mix::{EffectParameter, EffectSettingsCommand};

use mix::{spawn_mix_thread, MixThreadArgs};

/// Request to update the active effects chain inline during playback.
#[derive(Debug, Clone)]
pub struct InlineEffectsUpdate {
    /// The new DSP effect chain to apply, in processing order.
    pub effects: Vec<crate::dsp::effects::AudioEffect>,
    /// Duration in milliseconds to crossfade between the old and new chain.
    pub transition_ms: f32,
}

impl InlineEffectsUpdate {
    /// Create an inline effect update request.
    pub fn new(effects: Vec<crate::dsp::effects::AudioEffect>, transition_ms: f32) -> Self {
        Self {
            effects,
            transition_ms: transition_ms.max(0.0),
        }
    }
}

/// Request to update per-slot track mix settings inline during playback.
#[derive(Debug, Clone, Copy)]
pub struct InlineTrackMixUpdate {
    /// Zero-based index of the track slot whose mix parameters are being updated.
    pub slot_index: usize,
    /// New linear gain level for the track (1.0 = unity).
    pub level: f32,
    /// New stereo pan position (−1.0 = full left, +1.0 = full right).
    pub pan: f32,
}

/// Shared initialization inputs for [`PlayerEngine`].
pub struct PlayerEngineConfig {
    /// Optional externally-owned abort flag; a new flag is created if `None`.
    pub abort_option: Option<Arc<AtomicBool>>,
    /// Wall-clock start time (in seconds) used to synchronize playback position.
    pub start_time: f64,
    /// Shared buffer configuration applied at engine startup and during playback.
    pub buffer_settings: Arc<Mutex<PlaybackBufferSettings>>,
    /// Shared DSP effect chain applied to the final mix output.
    pub effects: Arc<Mutex<Vec<crate::dsp::effects::AudioEffect>>>,
    /// Shared structure into which the engine writes live DSP performance metrics.
    pub dsp_metrics: Arc<Mutex<DspChainMetrics>>,
    /// Monotonic counter incremented each time the effect chain should be reset.
    pub effects_reset: Arc<AtomicU64>,
    /// Shared effect inspection store written by the mix thread.
    pub effect_meter: Arc<EffectMeter>,
    /// Pending inline effects-chain swap to apply on the next mix cycle.
    pub inline_effects_update: Arc<Mutex<Option<InlineEffectsUpdate>>>,
    /// Pending per-track mix updates to apply on the next mix cycle.
    pub inline_track_mix_updates: Arc<Mutex<Vec<InlineTrackMixUpdate>>>,
    /// Command queue for incremental effect settings changes from the control path.
    pub effect_settings_commands: Arc<Mutex<Vec<EffectSettingsCommand>>>,
}

/// Internal playback engine used by the high-level
/// [`crate::playback::player::Player`].
#[derive(Debug)]
pub struct PlayerEngine {
    /// Set of track IDs that have decoded all samples and reached end-of-stream.
    finished_tracks: Arc<Mutex<Vec<u16>>>,
    start_time: f64,
    abort: Arc<AtomicBool>,
    buffer_notify: Arc<Condvar>,
    effects_reset: Arc<AtomicU64>,
    inline_effects_update: Arc<Mutex<Option<InlineEffectsUpdate>>>,
    inline_track_mix_updates: Arc<Mutex<Vec<InlineTrackMixUpdate>>>,
    prot: Arc<Mutex<Prot>>,
    buffer_settings: Arc<Mutex<PlaybackBufferSettings>>,
    effects: Arc<Mutex<Vec<crate::dsp::effects::AudioEffect>>>,
    dsp_metrics: Arc<Mutex<DspChainMetrics>>,
    effect_settings_commands: Arc<Mutex<Vec<EffectSettingsCommand>>>,
    effect_meter: Arc<EffectMeter>,
    mix_thread_handle: Option<JoinHandle<()>>,
}

impl PlayerEngine {
    /// Create a new engine for the given container and settings.
    pub fn new(prot: Arc<Mutex<Prot>>, config: PlayerEngineConfig) -> Self {
        let PlayerEngineConfig {
            abort_option,
            start_time,
            buffer_settings,
            effects,
            dsp_metrics,
            effects_reset,
            effect_meter,
            inline_effects_update,
            inline_track_mix_updates,
            effect_settings_commands,
        } = config;
        let buffer_notify = Arc::new(Condvar::new());
        let finished_tracks: Arc<Mutex<Vec<u16>>> = Arc::new(Mutex::new(Vec::new()));
        let abort = abort_option.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));

        Self {
            finished_tracks,
            start_time,
            buffer_notify,
            effects_reset,
            inline_effects_update,
            inline_track_mix_updates,
            abort,
            prot,
            buffer_settings,
            effects,
            dsp_metrics,
            effect_settings_commands,
            effect_meter,
            mix_thread_handle: None,
        }
    }

    /// Start the output loop and invoke `f` for each mixed chunk.
    pub fn run_output_loop(&mut self, f: &dyn Fn((SamplesBuffer, f64))) {
        let receiver = self.spawn_mix_receiver();

        for (mixer, length_in_seconds) in receiver {
            f((mixer, length_in_seconds));
        }
    }

    /// Legacy alias for [`Self::run_output_loop`].
    #[deprecated(note = "Use run_output_loop instead.")]
    pub fn reception_loop(&mut self, f: &dyn Fn((SamplesBuffer, f64))) {
        self.run_output_loop(f);
    }

    /// Start mixing and return a receiver for `(buffer, duration)` chunks.
    pub fn start_receiver(&mut self) -> Receiver<(SamplesBuffer, f64)> {
        self.spawn_mix_receiver()
    }

    fn spawn_mix_receiver(&mut self) -> Receiver<(SamplesBuffer, f64)> {
        let prot = self.lock_prot_invariant();
        let audio_info = prot.info.clone();
        drop(prot);

        let (receiver, handle) = spawn_mix_thread(MixThreadArgs {
            audio_info,
            buffer_notify: self.buffer_notify.clone(),
            effects_reset: self.effects_reset.clone(),
            inline_effects_update: self.inline_effects_update.clone(),
            inline_track_mix_updates: self.inline_track_mix_updates.clone(),
            finished_tracks: self.finished_tracks.clone(),
            prot: self.prot.clone(),
            abort: self.abort.clone(),
            start_time: self.start_time,
            buffer_settings: self.buffer_settings.clone(),
            effects: self.effects.clone(),
            dsp_metrics: self.dsp_metrics.clone(),
            effect_settings_commands: self.effect_settings_commands.clone(),
            effect_meter: self.effect_meter.clone(),
        });
        self.mix_thread_handle = Some(handle);
        receiver
    }

    /// Get the total duration (seconds) of the active selection.
    pub fn get_duration(&self) -> f64 {
        let prot = self.lock_prot_invariant();
        *prot.get_duration()
    }

    /// Get finished engine track keys as a detached snapshot.
    pub fn finished_track_keys(&self) -> Vec<u16> {
        self.lock_finished_tracks_recoverable().clone()
    }

    /// Return true if all tracks have reported end-of-stream.
    pub fn finished_buffering(&self) -> bool {
        let finished_tracks = self.lock_finished_tracks_recoverable();
        let prot = self.lock_prot_invariant();
        let keys = prot.get_keys();
        drop(prot);

        for key in keys {
            let Some(track_key) = u16::try_from(key).ok() else {
                warn!(
                    "treating track key {} as unfinished because it exceeds engine key width (u16)",
                    key
                );
                return false;
            };
            if !finished_tracks.contains(&track_key) {
                return false;
            }
        }

        true
    }

    /// Invariant-only poison policy: engine container metadata must remain coherent.
    fn lock_prot_invariant(&self) -> MutexGuard<'_, Prot> {
        lock_invariant(
            &self.prot,
            "player engine prot",
            "container selection and routing metadata must stay coherent",
        )
    }

    /// Recoverable poison policy: finished-track bookkeeping is rebuildable runtime state.
    fn lock_finished_tracks_recoverable(&self) -> MutexGuard<'_, Vec<u16>> {
        lock_recoverable(
            &self.finished_tracks,
            "player engine finished tracks",
            "finished-track bookkeeping is rebuildable runtime state",
        )
    }
}

impl Drop for PlayerEngine {
    fn drop(&mut self) {
        self.abort.store(true, std::sync::atomic::Ordering::SeqCst);
        self.buffer_notify.notify_all();
        if let Some(handle) = self.mix_thread_handle.take() {
            if handle.join().is_err() {
                log::warn!("mix thread panicked during join");
            }
        }
    }
}

#[cfg(test)]
mod tests;
