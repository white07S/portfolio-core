use venue_access::{Access, AccessMismatch, InvalidAccess};

#[test]
fn defaults_to_read_only() {
    assert_eq!(Access::default(), Access::ReadOnly);
}

#[test]
fn parses_and_displays_only_the_documented_values() {
    for (raw, mode) in [("read_only", Access::ReadOnly), ("read_write", Access::ReadWrite)] {
        assert_eq!(raw.parse::<Access>(), Ok(mode));
        assert_eq!(mode.to_string(), raw);
    }
}

#[test]
fn rejects_unknown_empty_and_noncanonical_values_with_a_typed_error() {
    for raw in [
        "",
        "write_only",
        "readonly",
        "read-write",
        "ReadOnly",
        "READ_WRITE",
        " read_only",
        "read_write ",
        "read_only\n",
        "read_write\0",
        "true",
        "réad_only",
    ] {
        assert_eq!(raw.parse::<Access>(), Err(InvalidAccess), "{raw:?}");
    }
    let error: &dyn std::error::Error = &InvalidAccess;
    assert_eq!(
        error.to_string(),
        "invalid access mode: expected read_only or read_write"
    );
}

#[test]
fn accepts_agreement_in_either_mode() {
    for mode in [Access::ReadOnly, Access::ReadWrite] {
        assert_eq!(mode.check_reported(mode), Ok(()));
    }
}

#[test]
fn refuses_both_mismatches_and_names_configured_and_reported_modes() {
    for (configured, reported, message) in [
        (
            Access::ReadOnly,
            Access::ReadWrite,
            "access mode mismatch: configured read_only, venue reported read_write",
        ),
        (
            Access::ReadWrite,
            Access::ReadOnly,
            "access mode mismatch: configured read_write, venue reported read_only",
        ),
    ] {
        let error = configured.check_reported(reported).unwrap_err();
        assert_eq!(error, AccessMismatch { configured, reported });
        let error: &dyn std::error::Error = &error;
        assert_eq!(error.to_string(), message);
    }
}
