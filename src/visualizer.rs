//! Live Spectrum Visualizer widget powered by a high-precision, zero-allocation
//! Real-Time FFT (Fast Fourier Transform) DSP engine.
//!
//! Features:
//! - Pre-allocated FFT buffers with zero allocations in the render loop.
//! - Pre-computed Hann Window to eliminate spectral leakage.
//! - Logarithmic frequency bands (20Hz to 16,000Hz) matching human hearing perception.
//! - Normalized Decibel (dB) scale with smooth gravity decay and peak hold caps.
//! - High-resolution sub-cell rendering using Unicode eighth-blocks for 8x vertical precision.

use std::sync::Arc;
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::Style,
    widgets::Widget,
};
use rustfft::{num_complex::Complex, Fft, FftPlanner};
use crate::config::VisualizerMode;
use crate::player::{SharedAudioBuffer, SharedStereoPeaks};
use crate::theme::ThemePalette;

pub const FFT_SIZE: usize = 1024;
pub const BARS_COUNT: usize = 32;

const MIN_FREQ: f32 = 20.0;
const MAX_FREQ: f32 = 16000.0;
const DEFAULT_SAMPLE_RATE: f32 = 44100.0;

const EIGHTH_BLOCKS: [char; 9] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// Manages FFT processing, windowing, logarithmic binning, and physics state.
pub struct SpectrumState {
    fft: Arc<dyn Fft<f32>>,
    fft_input: Vec<Complex<f32>>,
    fft_scratch: Vec<Complex<f32>>,
    hann_window: Vec<f32>,
    sample_copy_buf: Vec<f32>,
    sample_rate: f32,
    band_bins: [(usize, usize); BARS_COUNT],

    // Normalized bar heights (0.0 to 1.0)
    values: [f32; BARS_COUNT],
    // Peak cap positions (0.0 to 1.0)
    peaks: [f32; BARS_COUNT],
    // Peak hold counters in frames
    peak_hold: [u8; BARS_COUNT],

    // Stereo VU-meter levels (0.0 to 1.0) and peak holds
    vu_left: f32,
    vu_right: f32,
    vu_peak_left: f32,
    vu_peak_right: f32,
    vu_hold_left: u8,
    vu_hold_right: u8,
}

impl Default for SpectrumState {
    fn default() -> Self {
        Self::new()
    }
}

impl SpectrumState {
    pub fn new() -> Self {
        let mut planner = FftPlanner::new();
        let fft = planner.plan_fft_forward(FFT_SIZE);
        let scratch_len = fft.get_inplace_scratch_len();

        let fft_input = vec![Complex::new(0.0, 0.0); FFT_SIZE];
        let fft_scratch = vec![Complex::new(0.0, 0.0); scratch_len];
        let sample_copy_buf = vec![0.0; FFT_SIZE];

        // Precompute Hann window: w[n] = 0.5 * (1 - cos(2*pi*n / (N - 1)))
        let mut hann_window = Vec::with_capacity(FFT_SIZE);
        let n_minus_1 = (FFT_SIZE - 1) as f32;
        for n in 0..FFT_SIZE {
            let w = 0.5 * (1.0 - (2.0 * std::f32::consts::PI * n as f32 / n_minus_1).cos());
            hann_window.push(w);
        }

        let band_bins = Self::compute_band_bins(DEFAULT_SAMPLE_RATE);

        Self {
            fft,
            fft_input,
            fft_scratch,
            hann_window,
            sample_copy_buf,
            sample_rate: DEFAULT_SAMPLE_RATE,
            band_bins,
            values: [0.0; BARS_COUNT],
            peaks: [0.0; BARS_COUNT],
            peak_hold: [0; BARS_COUNT],
            vu_left: 0.0,
            vu_right: 0.0,
            vu_peak_left: 0.0,
            vu_peak_right: 0.0,
            vu_hold_left: 0,
            vu_hold_right: 0,
        }
    }

    fn compute_band_bins(sample_rate: f32) -> [(usize, usize); BARS_COUNT] {
        let bin_width = sample_rate / FFT_SIZE as f32;
        let max_freq = (sample_rate * 0.45).clamp(MIN_FREQ * 2.0, MAX_FREQ);
        let mut band_bins = [(0usize, 0usize); BARS_COUNT];

        for (i, slot) in band_bins.iter_mut().enumerate() {
            let ratio_low = i as f32 / BARS_COUNT as f32;
            let ratio_high = (i + 1) as f32 / BARS_COUNT as f32;

            let f_low = MIN_FREQ * (max_freq / MIN_FREQ).powf(ratio_low);
            let f_high = MIN_FREQ * (max_freq / MIN_FREQ).powf(ratio_high);

            let k_start = ((f_low / bin_width).floor() as usize).clamp(1, FFT_SIZE / 2 - 1);
            let mut k_end = ((f_high / bin_width).ceil() as usize).clamp(k_start + 1, FFT_SIZE / 2);
            if k_end <= k_start {
                k_end = k_start + 1;
            }

            *slot = (k_start, k_end);
        }

        band_bins
    }

    /// Recompute frequency bin ranges when the active track's sample rate changes.
    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        if sample_rate == 0 {
            return;
        }
        let sr = sample_rate as f32;
        if (sr - self.sample_rate).abs() > 1.0 {
            self.sample_rate = sr;
            self.band_bins = Self::compute_band_bins(sr);
        }
    }

    /// Advance FFT processing and physics state by one frame.
    /// Fully zero-allocation: copies samples, applies window, computes FFT, and applies physics in-place.
    pub fn update(&mut self, is_playing: bool, shared_buffer: &SharedAudioBuffer) {
        if is_playing {
            let mut samples_read = 0;

            // Non-blocking try_lock: if buffer is busy, reuse last samples or pad with 0
            if let Ok(buf) = shared_buffer.try_lock() {
                let avail = buf.len();
                let take = avail.min(FFT_SIZE);
                let start_idx = avail.saturating_sub(take);

                for (idx, sample) in buf.range(start_idx..).enumerate() {
                    self.sample_copy_buf[idx] = *sample;
                }
                samples_read = take;
            }

            // Zero-pad remainder if buffer didn't have full FFT_SIZE
            for i in samples_read..FFT_SIZE {
                self.sample_copy_buf[i] = 0.0;
            }

            // 1. Apply Hann Window to prevent spectral leakage
            for i in 0..FFT_SIZE {
                let windowed = self.sample_copy_buf[i] * self.hann_window[i];
                self.fft_input[i] = Complex::new(windowed, 0.0);
            }

            // 2. Perform in-place FFT
            self.fft.process_with_scratch(&mut self.fft_input, &mut self.fft_scratch);

            // 3. Compute magnitude for each logarithmic band
            for (b, &(k_start, k_end)) in self.band_bins.iter().enumerate() {
                let mut sum = 0.0f32;
                let mut max_val = 0.0f32;

                for k in k_start..k_end {
                    // Normalized complex magnitude
                    let mag = self.fft_input[k].norm() * (2.0 / FFT_SIZE as f32);
                    sum += mag;
                    if mag > max_val {
                        max_val = mag;
                    }
                }

                let count = (k_end - k_start).max(1) as f32;
                let energy = (sum / count) * 0.4 + max_val * 0.6;

                // 4. Convert to normalized Decibel (dB) scale
                // Floor at -60 dB, ceiling at -5 dB
                let db = 20.0 * (energy + 1e-6).log10();
                let mut norm = ((db + 60.0) / 55.0).clamp(0.0, 1.0);

                // Treble equal-loudness compensation curve (boost higher bands)
                let boost = 1.0 + (b as f32 / BARS_COUNT as f32) * 0.85;
                norm = (norm * boost).clamp(0.0, 1.0);

                // 5. Smooth Gravity / Peak Decay
                // Attack: fast rise
                // Decay: smooth gravity fall
                if norm > self.values[b] {
                    self.values[b] = self.values[b] * 0.25 + norm * 0.75;
                } else {
                    self.values[b] = (self.values[b] - 0.045).max(0.0);
                }

                // Peak cap physics
                if self.values[b] >= self.peaks[b] {
                    self.peaks[b] = self.values[b];
                    self.peak_hold[b] = 5; // hold for 5 frames
                } else if self.peak_hold[b] > 0 {
                    self.peak_hold[b] -= 1;
                } else {
                    self.peaks[b] = (self.peaks[b] - 0.02).max(0.0);
                }
            }
        } else {
            // Decay to zero when paused or stopped
            for i in 0..BARS_COUNT {
                self.values[i] = (self.values[i] - 0.05).max(0.0);
                self.peaks[i] = (self.peaks[i] - 0.05).max(0.0);
                self.peak_hold[i] = 0;
            }
            self.sample_copy_buf.fill(0.0);
        }
    }

    /// Update smoothed Stereo VU-meter levels from captured per-channel peaks.
    pub fn update_stereo(&mut self, is_playing: bool, stereo_peaks: &SharedStereoPeaks) {
        let (raw_l, raw_r) = if is_playing {
            if let Ok(mut peaks) = stereo_peaks.try_lock() {
                let pair = *peaks;
                *peaks = (0.0, 0.0);
                pair
            } else {
                (0.0, 0.0)
            }
        } else {
            (0.0, 0.0)
        };

        Self::step_vu_channel(
            is_playing,
            raw_l,
            &mut self.vu_left,
            &mut self.vu_peak_left,
            &mut self.vu_hold_left,
        );
        Self::step_vu_channel(
            is_playing,
            raw_r,
            &mut self.vu_right,
            &mut self.vu_peak_right,
            &mut self.vu_hold_right,
        );
    }

    fn step_vu_channel(
        is_playing: bool,
        raw_amp: f32,
        level: &mut f32,
        peak: &mut f32,
        hold: &mut u8,
    ) {
        if is_playing {
            let db = 20.0 * (raw_amp + 1e-6).log10();
            let norm = ((db + 48.0) / 48.0).clamp(0.0, 1.0);
            if norm > *level {
                *level = *level * 0.25 + norm * 0.75;
            } else {
                *level = (*level - 0.035).max(0.0);
            }

            if *level >= *peak {
                *peak = *level;
                *hold = 12;
            } else if *hold > 0 {
                *hold -= 1;
            } else {
                *peak = (*peak - 0.015).max(0.0);
            }
        } else {
            *level = (*level - 0.05).max(0.0);
            *peak = (*peak - 0.05).max(0.0);
            *hold = 0;
        }
    }
}

/// Multi-mode Visualizer Widget for Ratatui (FFT Spectrum, Oscilloscope, Stereo VU-Meter).
pub struct SpectrumVisualizer<'a> {
    pub state: &'a SpectrumState,
    pub palette: &'a ThemePalette,
    pub mode: VisualizerMode,
}

impl<'a> SpectrumVisualizer<'a> {
    pub fn new(state: &'a SpectrumState, palette: &'a ThemePalette) -> Self {
        Self {
            state,
            palette,
            mode: VisualizerMode::Spectrum,
        }
    }

    pub fn with_mode(
        state: &'a SpectrumState,
        palette: &'a ThemePalette,
        mode: VisualizerMode,
    ) -> Self {
        Self {
            state,
            palette,
            mode,
        }
    }
}

impl<'a> Widget for SpectrumVisualizer<'a> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        if area.width < 10 || area.height < 3 {
            return;
        }

        match self.mode {
            VisualizerMode::Spectrum => self.render_spectrum(area, buf),
            VisualizerMode::Oscilloscope => self.render_oscilloscope(area, buf),
            VisualizerMode::StereoVu => self.render_stereo_vu(area, buf),
        }
    }
}

impl<'a> SpectrumVisualizer<'a> {
    fn render_spectrum(&self, area: Rect, buf: &mut Buffer) {

        let num_bars = BARS_COUNT.min((area.width / 2) as usize);
        if num_bars == 0 {
            return;
        }

        let bar_width: u16 = (area.width / num_bars as u16).max(1);
        let used_width = bar_width * num_bars as u16;
        let x_offset = area.x + area.width.saturating_sub(used_width) / 2;
        let total_sub_levels = area.height as usize * 8;

        for i in 0..num_bars {
            let col_x = x_offset + (i as u16 * bar_width);
            if col_x >= area.right() {
                break;
            }

            // Merge frequency bands proportionally when terminal is narrower than 32 bars
            let b_start = i * BARS_COUNT / num_bars;
            let b_end = ((i + 1) * BARS_COUNT / num_bars)
                .max(b_start + 1)
                .min(BARS_COUNT);
            let mut val = 0.0f32;
            let mut peak = 0.0f32;
            for b in b_start..b_end {
                val = val.max(self.state.values[b]);
                peak = peak.max(self.state.peaks[b]);
            }

            // 8x sub-cell height calculation
            let bar_sub_h = ((val * total_sub_levels as f32).round() as usize).min(total_sub_levels);
            let peak_sub = (peak * total_sub_levels as f32).round() as usize;
            let peak_row = (peak_sub.saturating_sub(1) / 8).min(area.height as usize - 1);

            // Draw vertical column from bottom upwards
            for y_off in 0..area.height as usize {
                let y = area.bottom().saturating_sub(1 + y_off as u16);
                if y < area.top() {
                    break;
                }

                // Vertical color gradient driven by active retro theme
                let color = if y_off < (area.height as usize * 35 / 100) {
                    self.palette.spectrum_low
                } else if y_off < (area.height as usize * 70 / 100) {
                    self.palette.spectrum_mid
                } else {
                    self.palette.spectrum_high
                };

                let cell_sub_bottom = y_off * 8;
                let cell_sub_top = cell_sub_bottom + 8;

                let (ch, style) = if bar_sub_h >= cell_sub_top {
                    // Fully solid block cell
                    ('█', Style::default().fg(color))
                } else if bar_sub_h > cell_sub_bottom {
                    // Partial top cell: select precise eighth-block (1..=7)
                    let fraction = (bar_sub_h - cell_sub_bottom).clamp(1, 8);
                    (EIGHTH_BLOCKS[fraction], Style::default().fg(color))
                } else if y_off == peak_row && peak > 0.05 {
                    // Floating peak cap
                    ('▀', Style::default().fg(self.palette.spectrum_peak))
                } else if y_off == 0 {
                    // Subtle hardware LED floor rail when silent
                    ('▁', Style::default().fg(self.palette.spectrum_floor))
                } else {
                    (' ', Style::default())
                };

                let w = (bar_width.saturating_sub(1)).max(1);
                for w_off in 0..w {
                    let x = col_x + w_off;
                    if x < area.right() {
                        if let Some(cell) = buf.cell_mut((x, y)) {
                            if ch != ' ' {
                                cell.set_char(ch).set_style(style);
                            }
                        }
                    }
                }
            }
        }
    }

    fn render_oscilloscope(&self, area: Rect, buf: &mut Buffer) {
        let samples = &self.state.sample_copy_buf;
        let width = area.width as usize;
        let height = area.height as usize;
        let sub_rows = height * 2;

        // Rising-edge zero-crossing trigger in the first half of the buffer for a stable waveform
        let search_end = (samples.len() / 2).max(1);
        let mut trigger = 0usize;
        for i in 1..search_end {
            if samples[i - 1] <= 0.0 && samples[i] > 0.0 {
                trigger = i;
                break;
            }
        }

        let window = (samples.len() - trigger).min(512).max(1);
        let mid_y = area.y + area.height / 2;

        // Subtle center baseline
        for x in area.x..area.right() {
            if let Some(cell) = buf.cell_mut((x, mid_y)) {
                cell.set_char('─')
                    .set_style(Style::default().fg(self.palette.spectrum_floor));
            }
        }

        let mut prev_sub_y: Option<usize> = None;
        for col in 0..width {
            let s_idx = trigger + (col * window / width.max(1));
            let amp = samples.get(s_idx).copied().unwrap_or(0.0).clamp(-1.0, 1.0);
            let norm = (1.0 - amp) * 0.5;
            let sub_y = ((norm * (sub_rows.saturating_sub(1)) as f32).round() as usize)
                .min(sub_rows.saturating_sub(1));

            let (y_start, y_end) = match prev_sub_y {
                Some(py) => (py.min(sub_y), py.max(sub_y)),
                None => (sub_y, sub_y),
            };
            prev_sub_y = Some(sub_y);

            let x = area.x + col as u16;
            for cell_row in 0..height {
                let top_sub = cell_row * 2;
                let bot_sub = top_sub + 1;
                let top_on = top_sub >= y_start && top_sub <= y_end;
                let bot_on = bot_sub >= y_start && bot_sub <= y_end;

                if !top_on && !bot_on {
                    continue;
                }

                let ch = match (top_on, bot_on) {
                    (true, true) => '█',
                    (true, false) => '▀',
                    (false, true) => '▄',
                    (false, false) => unreachable!(),
                };

                let dist = ((cell_row as f32 - (height as f32 - 1.0) * 0.5).abs()
                    / (height as f32 * 0.5).max(1.0))
                .clamp(0.0, 1.0);
                let color = if dist < 0.35 {
                    self.palette.spectrum_low
                } else if dist < 0.72 {
                    self.palette.spectrum_mid
                } else {
                    self.palette.spectrum_high
                };

                if let Some(cell) = buf.cell_mut((x, area.y + cell_row as u16)) {
                    cell.set_char(ch).set_style(Style::default().fg(color));
                }
            }
        }
    }

    fn render_stereo_vu(&self, area: Rect, buf: &mut Buffer) {
        let label_w: u16 = 3; // "L  " / "R  "
        let db_w: u16 = 6; // " -0dB"
        let bar_w = area.width.saturating_sub(label_w + db_w + 2);
        if bar_w < 4 {
            return;
        }

        let center_y = area.y + area.height / 2;
        let l_y = center_y.saturating_sub(1).max(area.y);
        let r_y = (l_y + 1).min(area.bottom().saturating_sub(1));

        self.draw_vu_row(
            buf,
            area.x,
            l_y,
            bar_w,
            "L ",
            self.state.vu_left,
            self.state.vu_peak_left,
        );
        self.draw_vu_row(
            buf,
            area.x,
            r_y,
            bar_w,
            "R ",
            self.state.vu_right,
            self.state.vu_peak_right,
        );

        // Subtle dB scale ruler below R channel if space permits
        let ruler_y = r_y + 1;
        if ruler_y < area.bottom() {
            let bar_start = area.x + label_w;
            let markers = [(0.0, "-48"), (0.5, "-24"), (0.75, "-12"), (1.0, "0dB")];
            for (pos, txt) in markers {
                let offset = ((pos * bar_w.saturating_sub(1) as f32).round() as u16)
                    .min(bar_w.saturating_sub(txt.len() as u16));
                let x0 = bar_start + offset;
                for (i, ch) in txt.chars().enumerate() {
                    let x = x0 + i as u16;
                    if x < area.right() {
                        if let Some(cell) = buf.cell_mut((x, ruler_y)) {
                            cell.set_char(ch)
                                .set_style(Style::default().fg(self.palette.text_muted));
                        }
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_vu_row(
        &self,
        buf: &mut Buffer,
        x0: u16,
        y: u16,
        bar_w: u16,
        label: &str,
        level: f32,
        peak: f32,
    ) {
        let mut x = x0;
        for ch in label.chars() {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_char(ch)
                    .set_style(Style::default().fg(self.palette.accent));
            }
            x += 1;
        }
        if let Some(cell) = buf.cell_mut((x, y)) {
            cell.set_char('[')
                .set_style(Style::default().fg(self.palette.border_dim));
        }
        x += 1;

        let filled = ((level * bar_w as f32).round() as u16).min(bar_w);
        let peak_col = ((peak * bar_w.saturating_sub(1) as f32).round() as u16)
            .min(bar_w.saturating_sub(1));

        for col in 0..bar_w {
            let ratio = col as f32 / bar_w.max(1) as f32;
            let color = if ratio < 0.6 {
                self.palette.spectrum_low
            } else if ratio < 0.85 {
                self.palette.spectrum_mid
            } else {
                self.palette.spectrum_high
            };

            let (ch, style) = if col < filled {
                ('█', Style::default().fg(color))
            } else if peak > 0.02 && col == peak_col {
                ('┃', Style::default().fg(self.palette.spectrum_peak))
            } else {
                ('░', Style::default().fg(self.palette.spectrum_floor))
            };

            if let Some(cell) = buf.cell_mut((x + col, y)) {
                cell.set_char(ch).set_style(style);
            }
        }

        let close_x = x + bar_w;
        if let Some(cell) = buf.cell_mut((close_x, y)) {
            cell.set_char(']')
                .set_style(Style::default().fg(self.palette.border_dim));
        }

        let db_val = if level <= 0.01 {
            " -∞dB".to_string()
        } else {
            let db = (level - 1.0) * 48.0;
            format!(" {:>3.0}dB", db)
        };
        for (i, ch) in db_val.chars().enumerate() {
            if let Some(cell) = buf.cell_mut((close_x + 1 + i as u16, y)) {
                cell.set_char(ch)
                    .set_style(Style::default().fg(self.palette.text_secondary));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ThemeKind;
    use crate::theme::ThemePalette;

    #[test]
    fn test_eighth_blocks_lowest_level_is_one_eighth_block() {
        assert_eq!(EIGHTH_BLOCKS[1], '▁');
    }

    #[test]
    fn test_set_sample_rate_recalculates_band_bins() {
        let mut state = SpectrumState::new();
        let bins_44k = state.band_bins;
        state.set_sample_rate(96_000);
        assert_ne!(state.band_bins, bins_44k);
    }

    #[test]
    fn test_render_downsamples_treble_when_narrow() {
        let mut state = SpectrumState::new();
        state.values[BARS_COUNT - 1] = 1.0;

        let palette = ThemePalette::for_kind(ThemeKind::CyanDeck);
        let area = Rect::new(0, 0, 24, 5);
        let mut buf = Buffer::empty(area);
        SpectrumVisualizer::new(&state, &palette).render(area, &mut buf);

        // With 12 bars over width 24, the last bar at x=22 must reflect the active treble band
        let cell = buf.cell((22, 4)).unwrap();
        assert_eq!(cell.symbol(), "█");
    }

    #[test]
    fn test_oscilloscope_renders_waveform_cells() {
        let mut state = SpectrumState::new();
        for (i, s) in state.sample_copy_buf.iter_mut().enumerate() {
            *s = ((i as f32) * 0.1).sin();
        }

        let palette = ThemePalette::for_kind(ThemeKind::CyanDeck);
        let area = Rect::new(0, 0, 30, 6);
        let mut buf = Buffer::empty(area);
        SpectrumVisualizer::with_mode(&state, &palette, VisualizerMode::Oscilloscope)
            .render(area, &mut buf);

        let non_empty = (0..area.height)
            .flat_map(|y| (0..area.width).map(move |x| (x, y)))
            .filter(|&(x, y)| {
                let sym = buf.cell((x, y)).unwrap().symbol();
                sym == "█" || sym == "▀" || sym == "▄"
            })
            .count();
        assert!(non_empty > 0, "oscilloscope should render waveform blocks");
    }

    #[test]
    fn test_stereo_vu_renders_left_and_right_channels() {
        let mut state = SpectrumState::new();
        state.vu_left = 0.75;
        state.vu_right = 0.5;
        state.vu_peak_left = 0.8;
        state.vu_peak_right = 0.6;

        let palette = ThemePalette::for_kind(ThemeKind::CyanDeck);
        let area = Rect::new(0, 0, 32, 5);
        let mut buf = Buffer::empty(area);
        SpectrumVisualizer::with_mode(&state, &palette, VisualizerMode::StereoVu)
            .render(area, &mut buf);

        assert_eq!(buf.cell((0, 1)).unwrap().symbol(), "L");
        assert_eq!(buf.cell((0, 2)).unwrap().symbol(), "R");
        assert_eq!(buf.cell((3, 1)).unwrap().symbol(), "█");
    }
}
