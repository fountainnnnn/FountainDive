/// Average the area covered by each output sample. Measuring both sample
/// periods in integer ticks keeps fractional ratios exact across callbacks.
pub(super) struct Converter {
    input_hz: u32,
    output_hz: u32,
    remaining: u32,
    sum: f64,
}

impl Converter {
    pub(super) fn new(input_hz: u32, output_hz: u32) -> Self {
        Self {
            input_hz,
            output_hz,
            remaining: input_hz,
            sum: 0.0,
        }
    }

    pub(super) fn push(&mut self, value: f32, mut emit: impl FnMut(f32)) {
        let mut ticks = self.output_hz;
        while ticks > 0 {
            let step = self.remaining.min(ticks);
            self.sum += f64::from(value) * f64::from(step);
            self.remaining -= step;
            ticks -= step;
            if self.remaining == 0 {
                emit((self.sum / f64::from(self.input_hz)) as f32);
                self.sum = 0.0;
                self.remaining = self.input_hz;
            }
        }
    }
}
