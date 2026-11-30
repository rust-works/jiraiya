//! Helpers shared by the integration tests. Each `tests/*.rs` file is its own
//! crate, so a file that needs them declares `mod common;`.

use std::time::Duration;

/// Multiplies [`deadline`], for a machine slow enough that even the default
/// is too short: `JIRAIYA_TEST_TIMEOUT_SCALE=4 cargo test`.
const TIMEOUT_SCALE_VAR: &str = "JIRAIYA_TEST_TIMEOUT_SCALE";

/// [`deadline`] before scaling.
const BASE_DEADLINE: Duration = Duration::from_secs(60);

/// How long a test waits on a spawned binary or a server before calling it
/// hung: 60 s, times `JIRAIYA_TEST_TIMEOUT_SCALE` when that is set.
///
/// The limit only ends a test that would otherwise hang, so it is generous. A
/// passing test never waits for it, but the first run of a freshly linked
/// binary on a loaded machine can take several seconds (rust-works/jiraiya#214).
pub fn deadline() -> Duration {
    scaled(
        BASE_DEADLINE,
        std::env::var(TIMEOUT_SCALE_VAR).ok().as_deref(),
    )
}

/// `base` times the scale in `raw`, or `base` itself when `raw` is `None`. A
/// product too large for a [`Duration`] saturates, which tokio's `timeout`
/// treats as no deadline.
///
/// # Panics
///
/// If `raw` is not a finite positive number, so a mistyped scale fails loudly
/// instead of being ignored.
fn scaled(base: Duration, raw: Option<&str>) -> Duration {
    let Some(raw) = raw else {
        return base;
    };
    let scale = raw
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|scale| scale.is_finite() && *scale > 0.0);
    let Some(scale) = scale else {
        panic!("{TIMEOUT_SCALE_VAR} must be a positive number, got {raw:?}");
    };
    Duration::try_from_secs_f64(base.as_secs_f64() * scale).unwrap_or(Duration::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
