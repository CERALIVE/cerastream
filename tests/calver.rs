//! Stable workspace versions start at 2027.1.0. Build stamps are added separately.

pub(crate) fn is_release_calver(version: &str) -> bool {
    let mut parts = version.split('.');
    let (Some(year), Some(month), Some(patch), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    year.len() == 4
        && year.bytes().all(|b| b.is_ascii_digit())
        && year >= "2027"
        && matches!(
            month,
            "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "10" | "11" | "12"
        )
        && !patch.is_empty()
        && (patch == "0" || !patch.starts_with('0'))
        && patch.bytes().all(|b| b.is_ascii_digit())
}
