use rand::RngExt;
use rand_pcg::Pcg32;
use rand_seeder::Seeder;

/// Yields `limit` offsets in `[start, end)`, one uniform random time in each of `limit` equal slots. They strictly increase when the window is at least `limit` milliseconds long; in a shorter one, several are equal.
#[derive(Debug)]
pub(super) struct Spread {
    rng: Pcg32,
    start: i64,
    width: i64,
    limit: u64,
    index: u64,
}

impl Spread {
    /// Seeds from `{seed}-{key}` like the clock; `start` and `end` are milliseconds since the origin, and `end` must be after `start`.
    pub(super) fn new(key: &str, seed: u64, start: i64, end: i64, limit: u64) -> Self {
        Spread {
            rng: Seeder::from(&format!("{seed}-{key}")).into_rng(),
            start,
            width: end - start,
            limit,
            index: 0,
        }
    }

    fn slot_start(&self, index: u64) -> i64 {
        (self.width as i128 * index as i128 / self.limit as i128) as i64
    }
}

impl Iterator for Spread {
    type Item = i64;

    fn next(&mut self) -> Option<i64> {
        if self.index >= self.limit {
            return None;
        }
        let low = self.slot_start(self.index);
        let high = self.slot_start(self.index + 1);
        self.index += 1;
        Some(self.start + self.rng.random_range(low..high.max(low + 1)))
    }
}

#[cfg(test)]
mod tests {
    use super::Spread;

    #[test]
    fn yields_limit_strictly_increasing_offsets_in_the_window() {
        let offsets: Vec<_> = Spread::new("a", 1, 1_000, 1_000 + 86_400_000, 100).collect();

        assert_eq!(offsets.len(), 100);
        assert!(offsets.windows(2).all(|w| w[0] < w[1]));
        assert!(
            offsets
                .iter()
                .all(|&o| (1_000..1_000 + 86_400_000).contains(&o))
        );
    }

    #[test]
    fn every_quarter_gets_its_share() {
        let width = 365 * 86_400_000;
        let offsets: Vec<_> = Spread::new("a", 7, 0, width, 400).collect();

        for quarter in 0..4 {
            let low = width * quarter / 4;
            let high = width * (quarter + 1) / 4;
            let count = offsets
                .iter()
                .filter(|&&o| (low..high).contains(&o))
                .count();
            assert!((99..=101).contains(&count), "quarter {quarter}: {count}");
        }
    }

    #[test]
    fn gaps_are_jittered() {
        let offsets: Vec<_> = Spread::new("a", 1, 0, 86_400_000, 50).collect();
        let gaps: Vec<_> = offsets.windows(2).map(|w| w[1] - w[0]).collect();

        assert!(gaps.iter().any(|&gap| gap != gaps[0]));
    }

    #[test]
    fn the_same_seed_gives_the_same_offsets() {
        let first: Vec<_> = Spread::new("a", 3, 0, 86_400_000, 20).collect();
        let again: Vec<_> = Spread::new("a", 3, 0, 86_400_000, 20).collect();
        let other: Vec<_> = Spread::new("a", 4, 0, 86_400_000, 20).collect();

        assert_eq!(first, again);
        assert_ne!(first, other);
    }

    #[test]
    fn a_window_exactly_limit_long_uses_every_millisecond() {
        let offsets: Vec<_> = Spread::new("a", 1, 10, 15, 5).collect();

        assert_eq!(offsets, vec![10, 11, 12, 13, 14]);
    }

    #[test]
    fn a_window_shorter_than_limit_repeats_offsets_in_order() {
        let offsets: Vec<_> = Spread::new("a", 1, 10, 13, 7).collect();

        assert_eq!(offsets.len(), 7);
        assert!(offsets.windows(2).all(|w| w[0] <= w[1]), "{offsets:?}");
        assert!(offsets.iter().all(|o| (10..13).contains(o)), "{offsets:?}");
    }
}
