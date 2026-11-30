//! Tests of the helpers in `tests/common`, kept in a crate of their own so
//! they run once rather than in every crate that declares `mod common;`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::time::Duration;

use common::{scaled, TIMEOUT_SCALE_VAR};

const BASE: Duration = Duration::from_secs(10);

#[test]
fn an_unset_scale_keeps_the_base() {
    assert_eq!(scaled(BASE, None), BASE);
}

#[test]
fn a_scale_multiplies_the_base() {
    assert_eq!(scaled(BASE, Some("3")), Duration::from_secs(30));
    assert_eq!(scaled(BASE, Some(" 2.5 ")), Duration::from_secs(25));
    assert_eq!(scaled(BASE, Some("0.5")), Duration::from_secs(5));
}

#[test]
fn a_huge_scale_saturates() {
    assert_eq!(scaled(BASE, Some("1e300")), Duration::MAX);
}

#[test]
fn a_scale_that_is_not_a_positive_number_is_refused() {
    for raw in ["", "abc", "0", "-1", "NaN", "inf"] {
        let message = std::panic::catch_unwind(|| scaled(BASE, Some(raw)))
            .expect_err(raw)
            .downcast::<String>()
            .map(|message| *message)
            .unwrap_or_default();
        assert_eq!(
            message,
            format!("{TIMEOUT_SCALE_VAR} must be a positive number, got {raw:?}")
        );
    }
}
