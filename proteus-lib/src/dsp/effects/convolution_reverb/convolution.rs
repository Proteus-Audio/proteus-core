//! Convolution engine used by reverb and offline processing.
//!
//! Two implementations are provided:
//! - `real_fft` (default / feature `real-fft`): real FFT using `realfft`.
//! - `complex_fft` (feature `complex-fft`): full complex FFT using `rustfft`.
//!
//! Note: when both features are enabled, `real_fft` is used.
//!
//! Both are partitioned overlap-add convolvers with zero added latency. Input
//! blocks may have any length: a partially filled segment is re-transformed on
//! every call until it is full, so the output does not depend on how the input
//! was split into blocks.

#[cfg(all(feature = "complex-fft", not(feature = "real-fft")))]
mod complex_fft {
    use std::collections::VecDeque;
    use std::sync::Arc;

    use rustfft::{num_complex::Complex, Fft, FftPlanner};

    // Taken from https://github.com/BordenJardine/reverb_vst

    /// Overlap-add convolver based on complex FFTs.
    #[derive(Clone)]
    pub struct Convolver {
        /// FFT size used for each overlap-add block, in samples.
        pub fft_size: usize,
        ir_segments: Vec<Vec<Complex<f32>>>,
        /// Input spectra, newest first; the front frame is the segment being filled.
        previous_frame_q: VecDeque<Vec<Complex<f32>>>,
        /// Overlap tail from the previous segment, added to the current output.
        pub previous_tail: Vec<f32>,
        /// Samples received so far for the segment being filled (zero-padded).
        input_block: Vec<f32>,
        input_fill: usize,
        /// Contribution of all completed segments to the segment being filled.
        history_sum: Vec<Complex<f32>>,
        convolved: Vec<Complex<f32>>,
        time_domain: Vec<f32>,
        fft_processor: Arc<dyn Fft<f32>>,
        ifft_processor: Arc<dyn Fft<f32>>,
        scratch: Vec<Complex<f32>>,
    }

    impl Convolver {
        /// Create a new convolver for a single-channel impulse response.
        pub fn new(ir_signal: &[f32], fft_size: usize) -> Self {
            let mut planner = FftPlanner::<f32>::new();
            let fft_processor = planner.plan_fft_forward(fft_size);
            let ifft_processor = planner.plan_fft_inverse(fft_size);
            let segment_size = fft_size / 2;
            let scratch_len = fft_processor
                .get_inplace_scratch_len()
                .max(ifft_processor.get_inplace_scratch_len());

            let mut ir_segments: Vec<Vec<Complex<f32>>> = ir_signal
                .chunks(segment_size)
                .map(|chunk| {
                    let mut segment = vec![Complex { re: 0.0, im: 0.0 }; fft_size];
                    for (slot, sample) in segment.iter_mut().zip(chunk) {
                        slot.re = *sample;
                    }
                    fft_processor.process(&mut segment);
                    segment
                })
                .collect();
            if ir_segments.is_empty() {
                ir_segments.push(vec![Complex { re: 0.0, im: 0.0 }; fft_size]);
            }
            let silent_frame = vec![Complex { re: 0.0, im: 0.0 }; fft_size];
            Self {
                fft_size,
                previous_frame_q: vec![silent_frame.clone(); ir_segments.len()].into(),
                ir_segments,
                previous_tail: vec![0.0; segment_size],
                input_block: vec![0.0; segment_size],
                input_fill: 0,
                history_sum: silent_frame.clone(),
                convolved: silent_frame,
                time_domain: vec![0.0; fft_size],
                fft_processor,
                ifft_processor,
                scratch: vec![Complex { re: 0.0, im: 0.0 }; scratch_len],
            }
        }

        /// Process a block of input samples and return the convolved output.
        ///
        /// The output length matches the input length. Internal tails are
        /// preserved between calls, and blocks may have any length.
        pub fn process(&mut self, input_buffer: &[f32]) -> Vec<f32> {
            let segment_size = self.input_block.len();
            let mut output = Vec::with_capacity(input_buffer.len());
            let mut remaining = input_buffer;

            while !remaining.is_empty() {
                if self.input_fill == 0 {
                    self.start_segment();
                }
                let start = self.input_fill;
                let take = remaining.len().min(segment_size - start);
                let (block, rest) = remaining.split_at(take);
                self.input_block[start..start + take].copy_from_slice(block);
                remaining = rest;

                self.convolve_current_segment();
                output.extend(
                    self.time_domain[start..start + take]
                        .iter()
                        .zip(&self.previous_tail[start..start + take])
                        .map(|(sample, tail)| sample + tail),
                );

                self.input_fill += take;
                if self.input_fill == segment_size {
                    self.previous_tail
                        .copy_from_slice(&self.time_domain[segment_size..]);
                    self.input_fill = 0;
                }
            }

            output
        }

        /// Reset internal FFT history and tail buffers.
        pub fn clear_state(&mut self) {
            for frame in &mut self.previous_frame_q {
                frame.fill(Complex { re: 0.0, im: 0.0 });
            }
            self.previous_tail.fill(0.0);
            self.input_block.fill(0.0);
            self.input_fill = 0;
        }

        /// Begin a new input segment, recycling the oldest spectrum buffer.
        fn start_segment(&mut self) {
            self.input_block.fill(0.0);
            self.previous_frame_q.rotate_right(1);
            self.history_sum.fill(Complex { re: 0.0, im: 0.0 });
            for (frame, ir) in self.previous_frame_q.iter().zip(&self.ir_segments).skip(1) {
                multiply_accumulate(&mut self.history_sum, frame, ir);
            }
        }

        /// Transform the current segment and leave its convolution in `time_domain`.
        fn convolve_current_segment(&mut self) {
            let current = &mut self.previous_frame_q[0];
            current.fill(Complex { re: 0.0, im: 0.0 });
            for (slot, sample) in current.iter_mut().zip(&self.input_block) {
                slot.re = *sample;
            }
            self.fft_processor
                .process_with_scratch(current, &mut self.scratch);

            self.convolved.copy_from_slice(&self.history_sum);
            multiply_accumulate(&mut self.convolved, current, &self.ir_segments[0]);
            self.ifft_processor
                .process_with_scratch(&mut self.convolved, &mut self.scratch);
            let scale = 1.0 / self.fft_size as f32;
            for (sample, bin) in self.time_domain.iter_mut().zip(&self.convolved) {
                *sample = bin.re * scale;
            }
        }
    }

    /// In-place complex multiply-accumulate: `acc += lhs * rhs`.
    fn multiply_accumulate(acc: &mut [Complex<f32>], lhs: &[Complex<f32>], rhs: &[Complex<f32>]) {
        for ((acc_sample, lhs_sample), rhs_sample) in acc.iter_mut().zip(lhs).zip(rhs) {
            let re = (lhs_sample.re * rhs_sample.re) - (lhs_sample.im * rhs_sample.im);
            let im = (lhs_sample.im * rhs_sample.re) + (lhs_sample.re * rhs_sample.im);
            acc_sample.re += re;
            acc_sample.im += im;
        }
    }
}

#[cfg(feature = "real-fft")]
mod real_fft {
    use std::collections::VecDeque;
    use std::sync::Arc;

    use log::error;
    use realfft::{num_complex::Complex, ComplexToReal, RealFftPlanner, RealToComplex};

    /// Overlap-add convolver based on real FFTs.
    #[derive(Clone)]
    pub struct Convolver {
        /// FFT size used for each overlap-add block, in samples.
        pub fft_size: usize,
        ir_segments: Vec<Vec<Complex<f32>>>,
        /// Input spectra, newest first; the front frame is the segment being filled.
        previous_frame_q: VecDeque<Vec<Complex<f32>>>,
        /// Overlap tail from the previous segment, added to the current output.
        pub previous_tail: Vec<f32>,
        /// Samples received so far for the segment being filled (zero-padded).
        input_block: Vec<f32>,
        input_fill: usize,
        /// Contribution of all completed segments to the segment being filled.
        history_sum: Vec<Complex<f32>>,
        convolved: Vec<Complex<f32>>,
        time_domain: Vec<f32>,
        time_input: Vec<f32>,
        r2c: Arc<dyn RealToComplex<f32>>,
        c2r: Arc<dyn ComplexToReal<f32>>,
        scratch: Vec<Complex<f32>>,
    }

    impl Convolver {
        /// Create a new convolver for a single-channel impulse response.
        pub fn new(ir_signal: &[f32], fft_size: usize) -> Self {
            let mut planner = RealFftPlanner::<f32>::new();
            let r2c = planner.plan_fft_forward(fft_size);
            let c2r = planner.plan_fft_inverse(fft_size);
            let spectrum_len = (fft_size / 2) + 1;
            let segment_size = fft_size / 2;
            let scratch_len = r2c.get_scratch_len().max(c2r.get_scratch_len());

            let mut ir_segments: Vec<Vec<Complex<f32>>> = ir_signal
                .chunks(segment_size)
                .map(|chunk| {
                    let mut time_domain = vec![0.0_f32; fft_size];
                    time_domain[..chunk.len()].copy_from_slice(chunk);
                    let mut spectrum = vec![Complex { re: 0.0, im: 0.0 }; spectrum_len];
                    if let Err(err) = r2c.process(&mut time_domain, &mut spectrum) {
                        error!("real FFT failed while segmenting impulse response: {}", err);
                    }
                    spectrum
                })
                .collect();
            let silent_frame = vec![Complex { re: 0.0, im: 0.0 }; spectrum_len];
            if ir_segments.is_empty() {
                ir_segments.push(silent_frame.clone());
            }
            Self {
                fft_size,
                previous_frame_q: vec![silent_frame.clone(); ir_segments.len()].into(),
                ir_segments,
                previous_tail: vec![0.0; segment_size],
                input_block: vec![0.0; segment_size],
                input_fill: 0,
                history_sum: silent_frame.clone(),
                convolved: silent_frame,
                time_domain: vec![0.0; fft_size],
                time_input: vec![0.0; fft_size],
                r2c,
                c2r,
                scratch: vec![Complex { re: 0.0, im: 0.0 }; scratch_len],
            }
        }

        /// Process a block of input samples and return the convolved output.
        ///
        /// The output length matches the input length. Internal tails are
        /// preserved between calls, and blocks may have any length.
        pub fn process(&mut self, input_buffer: &[f32]) -> Vec<f32> {
            let segment_size = self.input_block.len();
            let mut output = Vec::with_capacity(input_buffer.len());
            let mut remaining = input_buffer;

            while !remaining.is_empty() {
                if self.input_fill == 0 {
                    self.start_segment();
                }
                let start = self.input_fill;
                let take = remaining.len().min(segment_size - start);
                let (block, rest) = remaining.split_at(take);
                self.input_block[start..start + take].copy_from_slice(block);
                remaining = rest;

                self.convolve_current_segment();
                output.extend(
                    self.time_domain[start..start + take]
                        .iter()
                        .zip(&self.previous_tail[start..start + take])
                        .map(|(sample, tail)| sample + tail),
                );

                self.input_fill += take;
                if self.input_fill == segment_size {
                    self.previous_tail
                        .copy_from_slice(&self.time_domain[segment_size..]);
                    self.input_fill = 0;
                }
            }

            output
        }

        /// Reset internal FFT history and tail buffers.
        pub fn clear_state(&mut self) {
            for frame in &mut self.previous_frame_q {
                frame.fill(Complex { re: 0.0, im: 0.0 });
            }
            self.previous_tail.fill(0.0);
            self.input_block.fill(0.0);
            self.input_fill = 0;
        }

        /// Begin a new input segment, recycling the oldest spectrum buffer.
        fn start_segment(&mut self) {
            self.input_block.fill(0.0);
            self.previous_frame_q.rotate_right(1);
            self.history_sum.fill(Complex { re: 0.0, im: 0.0 });
            for (frame, ir) in self.previous_frame_q.iter().zip(&self.ir_segments).skip(1) {
                multiply_accumulate(&mut self.history_sum, frame, ir);
            }
        }

        /// Transform the current segment and leave its convolution in `time_domain`.
        fn convolve_current_segment(&mut self) {
            let segment_size = self.input_block.len();
            self.time_input[..segment_size].copy_from_slice(&self.input_block);
            self.time_input[segment_size..].fill(0.0);
            let current = &mut self.previous_frame_q[0];
            if let Err(err) =
                self.r2c
                    .process_with_scratch(&mut self.time_input, current, &mut self.scratch)
            {
                error!("real FFT failed in convolver process: {}", err);
                self.time_domain.fill(0.0);
                return;
            }

            self.convolved.copy_from_slice(&self.history_sum);
            multiply_accumulate(&mut self.convolved, current, &self.ir_segments[0]);
            if let Err(err) = self.c2r.process_with_scratch(
                &mut self.convolved,
                &mut self.time_domain,
                &mut self.scratch,
            ) {
                error!("real IFFT failed in convolver process: {}", err);
                self.time_domain.fill(0.0);
                return;
            }
            let scale = 1.0 / self.fft_size as f32;
            for sample in &mut self.time_domain {
                *sample *= scale;
            }
        }
    }

    /// In-place complex multiply-accumulate: `acc += lhs * rhs`.
    fn multiply_accumulate(acc: &mut [Complex<f32>], lhs: &[Complex<f32>], rhs: &[Complex<f32>]) {
        for ((acc_sample, lhs_sample), rhs_sample) in acc.iter_mut().zip(lhs).zip(rhs) {
            let re = (lhs_sample.re * rhs_sample.re) - (lhs_sample.im * rhs_sample.im);
            let im = (lhs_sample.im * rhs_sample.re) + (lhs_sample.re * rhs_sample.im);
            acc_sample.re += re;
            acc_sample.im += im;
        }
    }
}

#[cfg(all(not(feature = "real-fft"), feature = "complex-fft"))]
pub use complex_fft::Convolver;

#[cfg(feature = "real-fft")]
pub use real_fft::Convolver;

#[cfg(test)]
mod tests {
    use super::Convolver;

    #[test]
    fn convolver_process_length_matches_input() {
        let mut convolver = Convolver::new(&[1.0, 0.5, 0.25], 64);
        let input = vec![0.1_f32; 32];
        let output = convolver.process(&input);
        assert_eq!(output.len(), input.len());
    }

    #[test]
    fn convolver_clear_state_resets_tail() {
        let mut convolver = Convolver::new(&[1.0, 0.5], 64);
        let _ = convolver.process(&[0.2_f32; 16]);
        convolver.clear_state();
        assert!(convolver
            .previous_tail
            .iter()
            .all(|sample| sample.abs() < 1e-9));
    }

    fn direct_convolution(input: &[f32], ir: &[f32]) -> Vec<f32> {
        (0..input.len())
            .map(|n| {
                ir.iter()
                    .enumerate()
                    .take(n + 1)
                    .map(|(k, gain)| gain * input[n - k])
                    .sum()
            })
            .collect()
    }

    #[test]
    fn convolver_output_does_not_depend_on_block_sizes() {
        let ir: Vec<f32> = (0..100).map(|i| 0.9_f32.powi(i)).collect();
        let input: Vec<f32> = (0..500).map(|i| ((i * 37) % 19) as f32 / 19.0).collect();
        let expected = direct_convolution(&input, &ir);

        for block_sizes in [&[32_usize][..], &[7], &[500], &[5, 32, 1, 50, 64]] {
            let mut convolver = Convolver::new(&ir, 64);
            let mut output = Vec::new();
            let mut sizes = block_sizes.iter().cycle();
            while output.len() < input.len() {
                let end = (output.len() + sizes.next().unwrap()).min(input.len());
                let block = convolver.process(&input[output.len()..end]);
                output.extend(block);
            }
            for (index, (actual, expected)) in output.iter().zip(&expected).enumerate() {
                assert!(
                    (actual - expected).abs() < 1e-4,
                    "blocks {block_sizes:?}: sample {index} was {actual}, expected {expected}"
                );
            }
        }
    }

    #[test]
    fn convolver_with_empty_impulse_response_is_silent() {
        let mut convolver = Convolver::new(&[], 64);
        assert_eq!(convolver.process(&[1.0; 40]), vec![0.0; 40]);
    }
}
