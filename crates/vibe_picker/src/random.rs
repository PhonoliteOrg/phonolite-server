//! A small seeded random source. A session's choices depend only on its seed and what it is told, so a copy of a
//! session told the same things picks the same songs.

/// SplitMix64: fast, well mixed, and enough for drawing songs. Not for anything secret.
#[derive(Clone, Debug)]
pub(crate) struct Random {
    state: u64,
}

impl Random {
    pub(crate) fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut value = self.state;
        value = (value ^ (value >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);

        value ^ (value >> 31)
    }

    /// Uniform in `[0, 1)`.
    pub(crate) fn uniform(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 * (1.0 / (1u64 << 53) as f64)
    }

    /// Uniform in `0..count`. `count` must be positive.
    pub(crate) fn below(&mut self, count: usize) -> usize {
        ((self.uniform() * count as f64) as usize).min(count - 1)
    }

    /// One standard normal number, by the Box–Muller method.
    pub(crate) fn normal(&mut self) -> f64 {
        let radius = (-2.0 * (1.0 - self.uniform()).ln()).sqrt();

        radius * (2.0 * std::f64::consts::PI * self.uniform()).cos()
    }

    /// An index drawn with probability proportional to `weights`. Non-positive weights are never drawn unless all are,
    /// in which case the last index is returned. `weights` must not be empty.
    pub(crate) fn weighted(&mut self, weights: &[f64]) -> usize {
        let total = weights.iter().filter(|weight| **weight > 0.0).sum::<f64>();
        let mut remaining = self.uniform() * total;
        let mut last = weights.len() - 1;
        for (index, &weight) in weights.iter().enumerate() {
            if weight > 0.0 {
                last = index;
                remaining -= weight;
                if remaining < 0.0 {
                    return index;
                }
            }
        }

        last
    }

    /// Up to `count` different items of `items`, in random order.
    pub(crate) fn sample(&mut self, items: &[usize], count: usize) -> Vec<usize> {
        let mut items = items.to_vec();
        let count = count.min(items.len());
        for index in 0..count {
            let other = index + self.below(items.len() - index);
            items.swap(index, other);
        }

        items.truncate(count);

        items
    }
}
