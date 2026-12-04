//! Tests of the helpers in `tests/common`, kept in a crate of their own so
//! they run once rather than in every crate that declares `mod common;`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use common::{binary, logged_binary, no_home, scaled, DEVELOPER_VARS, TIMEOUT_SCALE_VAR};

const BASE: Duration = Duration::from_secs(10);

/// What `command` sets, or removes (`None`), in the environment it inherits.
fn environment(command: &Command) -> HashMap<OsString, Option<OsString>> {
    command
        .get_envs()
        .map(|(name, value)| (name.to_owned(), value.map(OsStr::to_owned)))
        .collect()
}

#[test]
fn a_command_for_a_binary_keeps_the_developers_home_and_variables_from_it() {
    let environment = environment(&binary("jiraiya"));
    let home = no_home();
    assert!(!home.exists(), "{home:?}");
    assert_eq!(environment[OsStr::new("HOME")], Some(home.into_os_string()));
    assert_eq!(
        environment[OsStr::new("JIRAIYA_LOG_DISABLE")],
        Some("1".into())
    );
    for name in DEVELOPER_VARS.iter().chain(&["RUST_LOG"]) {
        assert_eq!(environment[OsStr::new(name)], None, "{name}");
    }
}

#[test]
fn a_logged_binary_writes_only_the_log_it_is_given() {
    let log = Path::new("log.jsonl");
    let environment = environment(&logged_binary("jiraiya", log));
    assert_eq!(
        environment[OsStr::new("JIRAIYA_LOG_FILE")],
        Some(log.into())
    );
    assert_eq!(environment[OsStr::new("JIRAIYA_LOG_DISABLE")], None);
    assert_eq!(
        environment[OsStr::new("HOME")],
        Some(no_home().into_os_string())
    );
}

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
