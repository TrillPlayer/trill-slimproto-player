// SPDX-License-Identifier: LGPL-2.1-only
/// Media frames are tracked with a fractional part to preserve the output
/// position when the device clock needs a small rate correction.
pub(crate) const UNIT: u64 = 1_000_000;

pub(crate) fn media_ms(cursor: u64, rate: u32) -> u32 {
    (cursor / (UNIT / 1000) / u64::from(rate)).min(u64::from(u32::MAX)) as u32
}

pub(crate) fn frames(available: usize, space: usize, phase: u64, step: u64, ended: bool) -> usize {
    if step == UNIT && phase == 0 {
        return available.min(space);
    }
    let usable = if ended { available } else { available.saturating_sub(1) };
    let distance = (usable as u64 * UNIT).saturating_sub(phase);
    space.min(distance.div_ceil(step) as usize)
}

pub(crate) fn render(
    mut samples: impl Iterator<Item = i32>, channels: usize, phase: u64, step: u64,
    count: usize, gain: [f64; 2], out: &mut Vec<i32>,
) {
    if step == UNIT && phase == 0 {
        out.extend(samples.take(count * channels).enumerate()
            .map(|(index, sample)| (f64::from(sample) * gain[index % channels]).round() as i32));
        return;
    }
    let mut left = [0; 2];
    let mut right = [0; 2];
    for sample in &mut left[..channels] {
        *sample = samples.next().expect("frame is buffered");
    }
    for (sample, previous) in right[..channels].iter_mut().zip(left) {
        *sample = samples.next().unwrap_or(previous);
    }
    let mut index = 0;
    for frame in 0..count {
        let position = phase + frame as u64 * step;
        while index < position / UNIT {
            left = right;
            for (sample, previous) in right[..channels].iter_mut().zip(left) {
                *sample = samples.next().unwrap_or(previous);
            }
            index += 1;
        }
        let fraction = (position % UNIT) as f64 / UNIT as f64;
        for channel in 0..channels {
            let a = f64::from(left[channel]);
            let b = f64::from(right[channel]);
            out.push(((a + (b - a) * fraction) * gain[channel]).round() as i32);
        }
    }
}
