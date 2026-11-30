//! The named limits are a contract: a document that says "4 MiB" and a
//! constant that drifts to 8 MiB is the same class of bug as a wrong exit code.

use cyberspine_binfmt::image::{MAX_IMAGE_LEN, format_parts, pack_version};
use cyberspine_binfmt::reason::MAX_REASON_LEN;

#[test]
fn the_documented_limits_are_what_the_code_enforces() {
    assert_eq!(MAX_IMAGE_LEN, 4 * 1024 * 1024, "docs/binfmt.md C0");
    assert_eq!(MAX_REASON_LEN, 4096, "docs/binfmt.md reason rows");
}

/// `docs/binfmt.md` §4 splits the version `5/5/6`. Every field must survive the
/// trip at its maximum, and a field that does not fit must be refused rather
/// than masked into a different version.
#[test]
fn every_version_field_fits_its_bits() {
    assert_eq!(format_parts(pack_version(31, 31, 63)), (31, 31, 63));

    for (major, minor, patch) in [(32, 0, 0), (0, 32, 0), (0, 0, 64)] {
        let packed = std::panic::catch_unwind(|| pack_version(major, minor, patch));
        assert!(
            packed.is_err(),
            "pack_version({major}, {minor}, {patch}) must not truncate"
        );
    }
}
