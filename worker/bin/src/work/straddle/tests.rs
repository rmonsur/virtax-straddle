use super::*;

#[test]
fn only_a_plain_id_becomes_part_of_a_path() {
    assert!(is_name("mch_0123-abc"));
    for wrong in ["", "../other", "a/b", "a.sock"] {
        assert!(!is_name(wrong), "{wrong}");
    }
}

#[test]
fn a_port_in_use_is_passed_over() {
    let here = Ipv4Addr::LOCALHOST;
    let port = free_port(here, 5).expect("a port");
    let _taken = TcpListener::bind((here, port)).expect("it is free");
    let other = free_port(here, 5).expect("another port");
    assert_ne!(port, other);
    assert!(PORTS.contains(&port) && PORTS.contains(&other));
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
