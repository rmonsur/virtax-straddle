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
