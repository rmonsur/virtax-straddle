use super::*;

mod over_a_connection;

#[test]
fn the_waits_are_told_by_how_many_were_no_longer() {
    let pulled = Pulled {
        waits: (1..=101).rev().map(Duration::from_millis).collect(),
        ..Pulled::default()
    };
    assert_eq!(pulled.wait(0.5), Duration::from_millis(51));
    assert_eq!(pulled.wait(1.0), Duration::from_millis(101));
    assert_eq!(Pulled::default().wait(1.0), Duration::ZERO);
}
