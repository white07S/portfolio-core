use semver::Version;

/// Only compare instruction counts from the same Valgrind major/minor release.
pub(crate) fn gate_counts(output: &str, baseline: &str, ci: bool) -> Result<bool, String> {
    let version = output
        .trim()
        .strip_prefix("valgrind-")
        .ok_or("expected `valgrind --version` to report valgrind-<version>")?;
    let actual = Version::parse(version).map_err(|error| error.to_string())?;
    let expected = Version::parse(baseline).map_err(|error| error.to_string())?;
    let matches = (actual.major, actual.minor) == (expected.major, expected.minor);
    if ci && !matches {
        return Err(format!(
            "Valgrind {actual} differs from baseline {expected}; measure the baseline again on \
             the hosted runner (CONTRIBUTING.md). No instruction counts were gated."
        ));
    }
    Ok(matches)
}

#[cfg(test)]
mod tests {
    #[test]
    fn matching_major_and_minor_gate_even_with_a_different_patch() {
        for ci in [false, true] {
            assert!(super::gate_counts("valgrind-3.22.0\n", "3.22.0", ci).unwrap());
            assert!(super::gate_counts("valgrind-3.22.1\n", "3.22.0", ci).unwrap());
        }
    }

    #[test]
    fn different_versions_report_locally_and_fail_ci_before_counting() {
        for version in ["valgrind-3.24.0", "valgrind-4.22.0"] {
            assert!(!super::gate_counts(version, "3.22.0", false).unwrap());
            assert!(
                super::gate_counts(version, "3.22.0", true)
                    .unwrap_err()
                    .contains("measure the baseline again")
            );
        }
    }

    #[test]
    fn unknown_versions_fail_closed() {
        for ci in [false, true] {
            for output in ["", "3.22.0", "valgrind-3.22", "valgrind-3.22.0\nextra"] {
                assert!(super::gate_counts(output, "3.22.0", ci).is_err());
            }
            assert!(super::gate_counts("valgrind-3.22.0", "unknown", ci).is_err());
        }
    }
}
