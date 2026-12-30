//! When somebody's states were measured (0.6.0).
//!
//! The states of the pedestrians and cars that a player's game runs used to
//! count as measured when they got to the server, and that is as uneven as the
//! way they came: at 15 m/s a car trembled by 15 cm on everybody else's screen
//! for every ten milliseconds that a packet took longer. Newer clients
//! number the batches by the clock that they number their player's states by,
//! one step for two milliseconds, and the time between two of them is taken
//! from there. An older client only counts, and a counter doesn't keep up with
//! the server's clock: for that one it stays the time of arrival.

/// Milliseconds that one step of the clock stands for.
const STEP_MS: i64 = 2;
/// Nothing for so long, or a clock that is so far off: it begins again.
const LOST_MS: i64 = 5_000;
const FAR_MS: i64 = 400;
/// So long it is looked at before it is called a clock or a counter.
const JUDGE_MS: i64 = 400;
/// The quickest way of the last while: of two such halves.
const HALF_MS: i64 = 2_000;

#[derive(Clone, Debug, Default)]
pub struct OwnTime {
    begun: bool,
    /// Where it began, and the last batch: its number, when it came, and what
    /// its number says, all counted from there.
    base_ms: u64,
    seq: u32,
    at: i64,
    said: i64,
    /// Where the judging began.
    from: (i64, i64),
    clock: Option<bool>,
    was: Option<bool>,
    /// The least that a batch came later than its number says, in this half
    /// and in the one before, and since when this half counts.
    least: [i64; 2],
    half_at: i64,
    /// The way that is taken off now. It follows `least` slowly when that grows.
    way: f64,
    last: u64,
}

impl OwnTime {
    /// The server's time when the batch with this number was as good as here:
    /// had it come as quickly as the quickest. Never later than `at_ms`.
    pub fn of(&mut self, seq: u32, at_ms: u64) -> u64 {
        let at = at_ms as i64 - self.base_ms as i64;
        let step = seq.wrapping_sub(self.seq) as i32 as i64 * STEP_MS;
        if !self.begun || at - self.at > LOST_MS || step > at - self.at + LOST_MS || step <= 0 {
            return self.begin(seq, at_ms);
        }
        let gap = at - self.at;
        self.seq = seq;
        self.at = at;
        self.said += step;
        if at - self.from.0 >= JUDGE_MS {
            let took = at - self.from.0;
            let is = (took - (self.said - self.from.1)).abs() * 5 < took * 2;
            // From one to the other only when it is said twice.
            if self.clock.is_none() || self.was == Some(is) {
                self.clock = Some(is);
            }
            self.was = Some(is);
            self.from = (at, self.said);
        }
        let late = at - self.said;
        if at - self.half_at >= HALF_MS {
            self.half_at = at;
            self.least = [late, self.least[0]];
        }
        self.least[0] = self.least[0].min(late);
        let least = self.least[0].min(self.least[1]) as f64;
        self.way = if least < self.way { least } else { (self.way + gap as f64 * 0.02).min(least) };
        if self.clock != Some(true) {
            self.last = at_ms;
            return at_ms;
        }
        if (late as f64 - self.way).abs() > FAR_MS as f64 {
            return self.begin(seq, at_ms);
        }
        let of = (self.base_ms as i64 + self.said + self.way.round() as i64) as u64;
        self.last = of.clamp(self.last.min(at_ms), at_ms);
        self.last
    }

    fn begin(&mut self, seq: u32, at_ms: u64) -> u64 {
        *self = Self { begun: true, base_ms: at_ms, seq, clock: self.clock, last: at_ms, ..Self::default() };
        at_ms
    }

    /// Whether its sender numbers by a clock, as far as is known.
    pub fn is_clock(&self) -> bool {
        self.clock == Some(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A way that takes `least` ms and now and then a good deal more.
    struct Way(u64);
    impl Way {
        fn next(&mut self) -> f64 {
            self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            ((self.0 >> 33) as f64) / f64::from(1u32 << 31)
        }
        fn late(&mut self) -> f64 {
            let u = self.next();
            -12.0 * (1.0 - u.min(0.9999)).ln()
        }
    }

    /// Batches every 50 ms or so, numbered by `number(ms)`; what the times between them are off by, on average.
    fn uneven(number: impl Fn(u32, f64) -> u32, seconds: u32) -> (f64, f64) {
        let (mut time, mut way) = (OwnTime::default(), Way(7));
        let (mut sent, mut came_last) = (0.0f64, 0.0f64);
        let (mut before, mut off, mut plain, mut n) = (None::<(f64, u64, u64)>, 0.0, 0.0, 0u32);
        for batch in 0..seconds * 20 {
            sent += 42.0 + 16.0 * way.next();
            let came = (sent + 31.0 + way.late()).max(came_last);
            came_last = came;
            let at = 1_798_000_000_000 + came as u64;
            let got = time.of(number(batch, sent), at);
            assert!(got <= at && at - got < 400, "{got} {at}");
            if let Some((sent_before, got_before, at_before)) = before {
                if batch > 60 {
                    let real = sent - sent_before;
                    off += ((got as f64 - got_before as f64) - real).abs();
                    plain += ((at - at_before) as f64 - real).abs();
                    n += 1;
                }
            }
            before = Some((sent, got, at));
        }
        (off / n as f64, plain / n as f64)
    }

    #[test]
    fn a_clock_keeps_its_steps_on_an_uneven_line() {
        let (off, plain) = uneven(|_, ms| 4_000_000_000 + (ms / 2.0) as u32, 60);
        assert!(plain > 8.0, "the line is not uneven: {plain:.1} ms");
        assert!(off < 1.3, "{off:.2} ms off, {plain:.1} ms by the time of arrival");
    }

    #[test]
    fn a_counter_stays_with_the_time_of_arrival() {
        let (mut time, mut way) = (OwnTime::default(), Way(3));
        for n in 0..400u64 {
            let at = 1_798_000_000_000 + n * 50 + way.late() as u64;
            assert_eq!(time.of(n as u32 + 1, at), at);
        }
        assert!(!time.is_clock());
    }

    #[test]
    fn a_longer_way_is_followed_and_a_pause_begins_anew() {
        let mut time = OwnTime::default();
        let mut at = 0;
        for n in 0..400u64 {
            let sent = n * 50;
            at = 1_798_000_000_000 + sent + if n < 200 { 30 } else { 90 };
            let got = time.of(77 + (sent / 2) as u32, at);
            assert!(got <= at && at - got <= 61);
            if n == 399 {
                assert!(at - got < 3, "still {} ms behind", at - got);
            }
        }
        // Ten seconds later, the same clock.
        let got = time.of(77 + (400 * 50 + 10_000) / 2, at + 10_000);
        assert_eq!(got, at + 10_000);
    }
}
