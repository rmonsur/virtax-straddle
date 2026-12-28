//! When a move stops copying a machine that writes faster than its rounds
//! carry, and switches with the rest still to come.

use std::time::Duration;

use super::super::straight::{Next, Ran};

/// What is left counts as no less than before from this many tenths of it on,
/// as in the rule for the rounds.
const NO_LESS_TENTHS: u64 = 9;
/// What the rounds' own rule can still close by slowing the machine for a
/// moment is left to it: less than this at the rate the round was carried.
const WORTH_IT: Duration = Duration::from_secs(1);

const WHY: &str = "it writes faster than its rounds carry: the rest comes after it runs";

/// Whether a move may switch with pages still to come, and whether it does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Late {
    /// It may not: this worker is not told to, or the other cannot take them.
    Never,
    May,
    /// The rounds are over, and what they left comes late.
    Does,
}

impl Late {
    pub fn of(may: bool) -> Self {
        match may {
            true => Self::May,
            false => Self::Never,
        }
    }

    /// What comes after a round, where the rounds' own rule says `next`: the
    /// switch at once when the round left as much as the one before, or when
    /// the move would be called off.
    pub fn instead_of(self, next: Next, ran: Ran) -> (Self, Next) {
        let ends = match &next {
            _ if self == Self::Never => false,
            Next::CallOff(_) => true,
            Next::Round | Next::Slow(_) => stuck(ran),
            Next::FreshRound | Next::Switch(_) => false,
        };
        match ends {
            true => (Self::Does, Next::Switch(WHY)),
            false => (self, next),
        }
    }
}

fn stuck(ran: Ran) -> bool {
    let no_less = ran
        .before
        .is_some_and(|before| ran.left.saturating_mul(10) >= before.saturating_mul(NO_LESS_TENTHS));
    no_less && ran.left as f64 > ran.rate * WORTH_IT.as_secs_f64()
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    fn ran(before: Option<u64>, left: u64, rate: f64) -> Ran {
        Ran {
            round: 1,
            left,
            before,
            rate,
            written: rate * 2.0,
            sent: left,
        }
    }

    #[test]
    fn a_round_that_left_as_much_as_the_one_before_is_the_last() {
        let (late, next) = Late::May.instead_of(Next::Round, ran(Some(4 * GIB), 4 * GIB, 117e6));
        assert_eq!((late, next), (Late::Does, Next::Switch(WHY)));
    }

    #[test]
    fn rounds_that_close_are_left_alone() {
        let shrinks = ran(Some(4 * GIB), GIB, 117e6);
        assert_eq!(
            Late::May.instead_of(Next::Round, shrinks),
            (Late::May, Next::Round)
        );
        let first = ran(None, 4 * GIB, 117e6);
        assert_eq!(
            Late::May.instead_of(Next::Round, first),
            (Late::May, Next::Round)
        );
    }

    #[test]
    fn what_is_carried_within_a_second_is_left_to_slowing_the_machine() {
        let small = ran(Some(64 << 20), 64 << 20, 1e9);
        assert_eq!(
            Late::May.instead_of(Next::Slow(0.5), small),
            (Late::May, Next::Slow(0.5))
        );
    }

    #[test]
    fn a_move_that_would_be_called_off_switches_instead() {
        let off = Next::CallOff(String::from("its rounds cannot close"));
        let last = ran(Some(4 * GIB), GIB, 117e6);
        assert_eq!(
            Late::May.instead_of(off.clone(), last),
            (Late::Does, Next::Switch(WHY))
        );
        assert_eq!(
            Late::Never.instead_of(off.clone(), last),
            (Late::Never, off)
        );
    }

    #[test]
    fn a_move_that_may_not_goes_on_as_before() {
        let stuck = ran(Some(4 * GIB), 4 * GIB, 117e6);
        assert_eq!(
            Late::Never.instead_of(Next::Slow(0.5), stuck),
            (Late::Never, Next::Slow(0.5))
        );
    }
}
