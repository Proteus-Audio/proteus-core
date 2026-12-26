//! Internal aligned sample buffer representation.
//!
//! This stores explicit audio sample spans and virtual zero spans in order so the
//! mixer can preserve exact alignment semantics without materializing large zero
//! buffers during startup/seek.

use std::collections::VecDeque;

/// One ordered span in an instance buffer.
#[derive(Debug, Clone)]
pub(super) enum BufferSegment {
    /// A virtual run of silent samples.
    Zeros(usize),
    /// Owned real samples with a read cursor.
    Samples { data: Vec<f32>, pos: usize },
}

/// FIFO of ordered sample/zero segments for a single instance.
#[derive(Debug, Clone, Default)]
pub(super) struct AlignedSampleBuffer {
    segments: VecDeque<BufferSegment>,
    len_samples: usize,
}

impl AlignedSampleBuffer {
    /// Create an empty aligned buffer for an instance.
    pub(super) fn with_capacity(_capacity_samples: usize) -> Self {
        Self::default()
    }

    /// Return the total queued sample count across all segments.
    pub(super) fn len(&self) -> usize {
        self.len_samples
    }

    /// Pop up to `out.len()` samples and add them to `out` span by span.
    ///
    /// Returns the number of samples popped, including virtual zeros.
    pub(super) fn mix_into(
        &mut self,
        out: &mut [f32],
        #[cfg(feature = "buffer-map")] mut observe: impl FnMut(f32),
    ) -> usize {
        let mut mixed = 0usize;
        while mixed < out.len() {
            let wanted = out.len() - mixed;
            let Some(front) = self.segments.front_mut() else {
                break;
            };
            let (taken, exhausted) = match front {
                BufferSegment::Zeros(count) => {
                    let taken = wanted.min(*count);
                    *count -= taken;
                    #[cfg(feature = "buffer-map")]
                    (0..taken).for_each(|_| observe(0.0));
                    (taken, *count == 0)
                }
                BufferSegment::Samples { data, pos } => {
                    let taken = wanted.min(data.len() - *pos);
                    let span = &data[*pos..*pos + taken];
                    for (target, value) in out[mixed..mixed + taken].iter_mut().zip(span) {
                        *target += value;
                    }
                    #[cfg(feature = "buffer-map")]
                    span.iter().for_each(|value| observe(*value));
                    *pos += taken;
                    (taken, *pos == data.len())
                }
            };
            mixed += taken;
            if exhausted {
                self.segments.pop_front();
            }
        }
        self.len_samples = self.len_samples.saturating_sub(mixed);
        mixed
    }

    /// Pop one sample from the head of the queue, expanding zero-runs on demand.
    #[cfg(test)]
    pub(super) fn pop_front(&mut self) -> Option<f32> {
        loop {
            let front = self.segments.front_mut()?;
            match front {
                BufferSegment::Zeros(count) => {
                    if *count == 0 {
                        self.segments.pop_front();
                        continue;
                    }
                    *count -= 1;
                    self.len_samples = self.len_samples.saturating_sub(1);
                    if *count == 0 {
                        self.segments.pop_front();
                    }
                    return Some(0.0);
                }
                BufferSegment::Samples { data, pos } => {
                    if *pos >= data.len() {
                        self.segments.pop_front();
                        continue;
                    }
                    let value = data[*pos];
                    *pos += 1;
                    self.len_samples = self.len_samples.saturating_sub(1);
                    if *pos >= data.len() {
                        self.segments.pop_front();
                    }
                    return Some(value);
                }
            }
        }
    }

    /// Append a run of virtual zeros, coalescing adjacent zero segments.
    pub(super) fn push_zeros(&mut self, count: usize) {
        if count == 0 {
            return;
        }
        match self.segments.back_mut() {
            Some(BufferSegment::Zeros(existing)) => {
                *existing = existing.saturating_add(count);
            }
            _ => self.segments.push_back(BufferSegment::Zeros(count)),
        }
        self.len_samples = self.len_samples.saturating_add(count);
    }

    /// Append owned copies of real samples from a slice.
    pub(super) fn push_samples_from_slice(&mut self, slice: &[f32]) {
        if slice.is_empty() {
            return;
        }
        self.segments.push_back(BufferSegment::Samples {
            data: slice.to_vec(),
            pos: 0,
        });
        self.len_samples = self.len_samples.saturating_add(slice.len());
    }

    /// Append an owned sample vector as a new segment.
    pub(super) fn push_owned_samples(&mut self, mut data: Vec<f32>) {
        if data.is_empty() {
            return;
        }
        if data.capacity() > data.len() {
            data.shrink_to_fit();
        }
        let len = data.len();
        self.segments
            .push_back(BufferSegment::Samples { data, pos: 0 });
        self.len_samples = self.len_samples.saturating_add(len);
    }
}

#[cfg(test)]
mod tests {
    use super::AlignedSampleBuffer;

    #[test]
    fn aligned_buffer_pops_zeros_and_samples_in_order() {
        let mut buffer = AlignedSampleBuffer::with_capacity(16);
        buffer.push_zeros(2);
        buffer.push_samples_from_slice(&[1.0, 2.0]);
        assert_eq!(buffer.len(), 4);
        assert_eq!(buffer.pop_front(), Some(0.0));
        assert_eq!(buffer.pop_front(), Some(0.0));
        assert_eq!(buffer.pop_front(), Some(1.0));
        assert_eq!(buffer.pop_front(), Some(2.0));
        assert_eq!(buffer.pop_front(), None);
    }

    #[test]
    fn aligned_buffer_coalesces_zero_segments() {
        let mut buffer = AlignedSampleBuffer::with_capacity(8);
        buffer.push_zeros(1);
        buffer.push_zeros(2);
        assert_eq!(buffer.len(), 3);
        assert_eq!(buffer.pop_front(), Some(0.0));
        assert_eq!(buffer.pop_front(), Some(0.0));
        assert_eq!(buffer.pop_front(), Some(0.0));
    }

    #[cfg(not(feature = "buffer-map"))]
    #[test]
    fn aligned_buffer_mix_into_spans_segments_and_adds() {
        let mut buffer = AlignedSampleBuffer::with_capacity(8);
        buffer.push_zeros(1);
        buffer.push_samples_from_slice(&[1.0, 2.0]);
        buffer.push_owned_samples(vec![3.0, 4.0]);

        let mut out = vec![0.5_f32; 4];
        assert_eq!(buffer.mix_into(&mut out), 4);
        assert_eq!(out, vec![0.5, 1.5, 2.5, 3.5]);
        assert_eq!(buffer.len(), 1);

        assert_eq!(buffer.mix_into(&mut out), 1);
        assert_eq!(out, vec![4.5, 1.5, 2.5, 3.5]);
        assert_eq!(buffer.len(), 0);
    }
}
