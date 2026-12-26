//! Sink and output-stream management helpers for the playback worker.

use rodio::buffer::SamplesBuffer;
use rodio::{OutputStream, OutputStreamBuilder, Sink};
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use log::{debug, error, warn};

use super::context::ThreadContext;
use super::runner::LoopState;
use super::timing::{
    publish_output_latency_metrics, queued_sink_ms, update_append_timing, update_chunk_lengths,
};
use super::transitions::check_runtime_state;
use crate::playback::player::runtime::now_ms;
use crate::playback::player::{OUTPUT_STREAM_OPEN_RETRIES, OUTPUT_STREAM_OPEN_RETRY_MS};

// Open the default output stream with bounded retry behavior.
//
// # Returns
//
// `Some(OutputStream)` on success, otherwise `None` after all retries fail.
pub(in crate::playback::player::runtime) fn open_output_stream_with_retry() -> Option<OutputStream>
{
    open_output_stream_with_retry_hooks(
        OUTPUT_STREAM_OPEN_RETRIES,
        OUTPUT_STREAM_OPEN_RETRY_MS,
        OutputStreamBuilder::open_default_stream,
        thread::sleep,
    )
}

fn open_output_stream_with_retry_hooks<Open, Sleep>(
    retries: usize,
    retry_ms: u64,
    mut open_fn: Open,
    mut sleep_fn: Sleep,
) -> Option<OutputStream>
where
    Open: FnMut() -> Result<OutputStream, rodio::StreamError>,
    Sleep: FnMut(Duration),
{
    for attempt in 1..=retries {
        match open_fn() {
            Ok(stream) => return Some(stream),
            Err(err) => {
                if attempt == retries {
                    error!(
                        "failed to open default output stream after {} attempts: {}",
                        retries, err
                    );
                    return None;
                }
                warn!(
                    "open_default_stream attempt {}/{} failed: {}",
                    attempt, retries, err
                );
                mut_sleep(&mut sleep_fn, retry_ms);
            }
        }
    }
    None
}

fn mut_sleep<Sleep>(sleep_fn: &mut Sleep, retry_ms: u64)
where
    Sleep: FnMut(Duration),
{
    sleep_fn(Duration::from_millis(retry_ms));
}

// Recreate and initialize the sink connected to the active mixer.
pub(super) fn initialize_sink(ctx: &ThreadContext, mixer: &rodio::mixer::Mixer) {
    let mut sink = ctx.lock_sink_recoverable();
    *sink = Sink::connect_new(mixer);
    sink.pause();
    sink.set_volume(0.0);
}

// Append startup silence pre-roll when configured.
pub(super) fn append_startup_silence(ctx: &ThreadContext) {
    let startup_silence_ms = ctx.lock_buffer_settings_recoverable().startup_silence_ms;
    if startup_silence_ms <= 0.0 {
        return;
    }

    let sample_rate = ctx.audio_info.sample_rate;
    let channels = ctx.audio_info.channels as u16;
    let samples =
        ((startup_silence_ms / 1000.0) * sample_rate as f32).ceil() as usize * channels as usize;
    let silence_buffer = SamplesBuffer::new(channels, sample_rate, vec![0.0_f32; samples.max(1)]);
    ctx.lock_sink_recoverable().append(silence_buffer);
}

// Fade out and pause the sink.
pub(super) fn pause_sink(
    ctx: &ThreadContext,
    loop_state: &LoopState,
    sink: &Sink,
    fade_seconds: f32,
) {
    let timestamp = *ctx.lock_time_passed_recoverable();
    let fade_increments = sink.volume() / (fade_seconds * 100.0);

    while sink.volume() > 0.0 && timestamp != loop_state.start_time {
        sink.set_volume(sink.volume() - fade_increments);
        thread::sleep(Duration::from_millis(10));
    }
    sink.pause();
}

// Start or resume sink playback with optional fade-in.
pub(super) fn resume_sink(ctx: &ThreadContext, sink: &Sink, fade_seconds: f32) {
    let target_volume = sanitize_volume(*ctx.lock_volume_recoverable());
    if let Some(elapsed_ms) = super::timing::play_trace_elapsed_ms(ctx) {
        debug!(
            "play trace: resume_sink begin fade_s={:.3} target_volume={:.3} +{}ms",
            fade_seconds, target_volume, elapsed_ms
        );
    }
    if fade_seconds <= 0.0 {
        sink.play();
        sink.set_volume(target_volume);
        if let Some(elapsed_ms) = super::timing::play_trace_elapsed_ms(ctx) {
            debug!(
                "play trace: resume_sink sink.play() immediate +{}ms",
                elapsed_ms
            );
        }
        return;
    }

    let mut current = sink.volume().clamp(0.0, target_volume);
    if (target_volume - current).abs() <= f32::EPSILON && target_volume > 0.0 {
        current = 0.0;
    }
    sink.set_volume(current);
    let fade_increments = ((target_volume - current) / (fade_seconds * 100.0)).max(0.000_001);
    sink.play();
    if let Some(elapsed_ms) = super::timing::play_trace_elapsed_ms(ctx) {
        debug!("play trace: resume_sink sink.play() +{}ms", elapsed_ms);
    }
    while sink.volume() < target_volume {
        sink.set_volume((sink.volume() + fade_increments).min(target_volume));
        thread::sleep(Duration::from_millis(5));
    }
    if let Some(elapsed_ms) = super::timing::play_trace_elapsed_ms(ctx) {
        debug!("play trace: resume_sink fade complete +{}ms", elapsed_ms);
    }
}

// Clamp a requested volume to a usable gain; `clamp` below panics on a bad range.
fn sanitize_volume(volume: f32) -> f32 {
    if volume.is_finite() {
        volume.max(0.0)
    } else {
        0.0
    }
}

// Block append path until sink queue depth is below configured limits.
//
// Enforces both chunk-count and time-based backpressure. The two controls
// are orthogonal: either, both, or neither may be active. When both are
// active the stricter effective cap wins (both must pass).
pub(super) fn wait_for_sink_capacity(
    ctx: &ThreadContext,
    loop_state: &mut LoopState,
    playback_id: u64,
    next_chunk_seconds: f64,
) -> bool {
    let settings = ctx.lock_buffer_settings_recoverable();
    let max_sink_chunks = settings.max_sink_chunks;
    let max_sink_latency_ms = settings.max_sink_latency_ms;
    drop(settings);

    if max_sink_chunks == 0 && max_sink_latency_ms.is_none() {
        return true;
    }

    loop {
        if ctx.abort.load(Ordering::SeqCst) {
            return false;
        }
        if ctx.playback_id_atomic.load(Ordering::SeqCst) != playback_id {
            return false;
        }

        update_chunk_lengths(ctx, loop_state);

        let chunk_ok = max_sink_chunks == 0 || ctx.lock_sink_recoverable().len() < max_sink_chunks;
        let queued_ms = queued_sink_ms(loop_state);
        let latency_ok =
            latency_budget_allows_append(queued_ms, next_chunk_seconds, max_sink_latency_ms);

        if chunk_ok && latency_ok {
            return true;
        }

        if !check_runtime_state(ctx, loop_state) {
            return false;
        }
        ctx.worker_notify.wait_timeout(Duration::from_millis(20));
    }
}

fn latency_budget_allows_append(
    current_queued_ms: f64,
    next_chunk_seconds: f64,
    max_sink_latency_ms: Option<f32>,
) -> bool {
    max_sink_latency_ms.is_none_or(|budget_ms| {
        let next_chunk_ms = next_chunk_seconds.max(0.0) * 1000.0;
        let projected_queued_ms = current_queued_ms + next_chunk_ms;
        // A single append chunk is the minimum unit the worker can admit here.
        let effective_budget_ms = (budget_ms as f64).max(next_chunk_ms);
        projected_queued_ms <= effective_budget_ms + f64::EPSILON
    })
}

// Append one chunk to the sink and update runtime telemetry/state.
pub(super) fn update_sink(
    ctx: &ThreadContext,
    loop_state: &mut LoopState,
    playback_id: u64,
    chunk: (SamplesBuffer, f64),
) {
    let (mixer, length_in_seconds) = chunk;

    if ctx.playback_id_atomic.load(Ordering::SeqCst) != playback_id {
        return;
    }
    if !wait_for_sink_capacity(ctx, loop_state, playback_id, length_in_seconds) {
        return;
    }

    let (delay_ms, late) = update_append_timing(loop_state, length_in_seconds);
    let trace_ms = ctx.play_command_ms.load(Ordering::Relaxed);
    let now = now_ms();
    let prev_last_chunk_ms = ctx.last_chunk_ms.load(Ordering::Relaxed);
    if trace_ms > 0 && prev_last_chunk_ms < trace_ms {
        debug!(
            "play trace: first sink append after command chunk_ms={:.2} delay_ms={:.2} late={} +{}ms",
            length_in_seconds * 1000.0,
            delay_ms,
            late,
            now.saturating_sub(trace_ms)
        );
    }
    // Release: publish first-chunk event to any Acquire load of audio_heard.
    ctx.audio_heard.store(true, Ordering::Release);
    ctx.last_chunk_ms.store(now, Ordering::Relaxed);

    ctx.lock_output_meter_recoverable().push_samples(&mixer);

    {
        let mut metrics = ctx.lock_dsp_metrics_recoverable();
        metrics.late_append_count = loop_state.lock_append_timing_recoverable().2;
        metrics.late_append_active = late;
    }

    let sink = ctx.lock_sink_recoverable();
    let append_jitter_log_ms = ctx.lock_buffer_settings_recoverable().append_jitter_log_ms;
    if append_jitter_log_ms > 0.0 && (late || delay_ms > append_jitter_log_ms as f64) {
        let expected_ms = length_in_seconds * 1000.0;
        log::info!(
            "append jitter: delta={:.2}ms expected={:.2}ms late={} threshold={:.2}ms sink_len={}",
            delay_ms,
            expected_ms,
            late,
            append_jitter_log_ms,
            sink.len()
        );
    }

    sink.append(mixer);
    drop(sink);
    loop_state
        .lock_chunk_lengths_recoverable()
        .push_back(length_in_seconds);

    update_chunk_lengths(ctx, loop_state);
    publish_output_latency_metrics(ctx, loop_state, Some(length_in_seconds * 1000.0));
    check_runtime_state(ctx, loop_state);
}

#[cfg(test)]
mod tests {
    use super::{latency_budget_allows_append, open_output_stream_with_retry_hooks};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn sanitize_volume_rejects_unusable_gains() {
        assert_eq!(super::sanitize_volume(0.5), 0.5);
        assert_eq!(super::sanitize_volume(-1.0), 0.0);
        assert_eq!(super::sanitize_volume(f32::NAN), 0.0);
    }

    #[test]
    fn open_output_stream_retry_hooks_exhaust_retries_without_sleeping_real_time() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let sleep_calls = Arc::new(AtomicUsize::new(0));
        let attempts_ref = attempts.clone();
        let sleep_ref = sleep_calls.clone();

        let stream = open_output_stream_with_retry_hooks(
            3,
            10,
            move || {
                attempts_ref.fetch_add(1, Ordering::Relaxed);
                Err(rodio::StreamError::NoDevice)
            },
            move |_| {
                sleep_ref.fetch_add(1, Ordering::Relaxed);
            },
        );

        assert!(stream.is_none());
        assert_eq!(attempts.load(Ordering::Relaxed), 3);
        assert_eq!(sleep_calls.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn latency_budget_allows_append_when_projected_backlog_fits_budget() {
        assert!(latency_budget_allows_append(30.0, 0.03, Some(60.0)));
    }

    #[test]
    fn latency_budget_blocks_append_when_projected_backlog_exceeds_budget() {
        assert!(!latency_budget_allows_append(40.0, 0.03, Some(60.0)));
    }

    #[test]
    fn latency_budget_allows_one_chunk_when_budget_is_smaller_than_chunk() {
        assert!(latency_budget_allows_append(0.0, 0.03, Some(0.0)));
        assert!(!latency_budget_allows_append(5.0, 0.03, Some(0.0)));
    }
}
