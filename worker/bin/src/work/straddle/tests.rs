use super::*;

#[test]
fn only_a_plain_id_becomes_part_of_a_path() {
    assert!(is_name("mch_0123-abc"));
    for wrong in ["", "../other", "a/b", "a.sock"] {
        assert!(!is_name(wrong), "{wrong}");
    }
}

#[test]
fn a_machine_started_again_on_its_other_worker_takes_the_first_as_its_second() {
    let other = |this: &str, label| other_than(&this.into(), label);
    for (this, label, with) in [
        ("one", "two", "two"),
        ("one", "one,two", "two"),
        ("two", "one, two", "one"),
    ] {
        assert_eq!(other(this, label).expect("a worker"), with.into());
    }
    let refused = other("two", "two").expect_err("one worker is not two");
    assert!(refused.to_string().contains("is on already"), "{refused}");
}
