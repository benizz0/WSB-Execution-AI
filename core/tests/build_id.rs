//! The host accepts only an agent from the same build.

use wsb_core::BUILD_ID;
use wsb_core::host::client::{check_agent_build, hello_build_id};

#[test]
fn build_id_is_versioned() {
    assert!(
        BUILD_ID.starts_with(env!("CARGO_PKG_VERSION")),
        "{BUILD_ID}"
    );
}

#[test]
fn same_build_is_accepted() {
    let info = format!("computer=X;user=Y;agent_version=0.2.0;build={BUILD_ID}");
    assert_eq!(hello_build_id(&info), Some(BUILD_ID));
    check_agent_build(&info).unwrap();
    // Desktop agent: extra fields after the build.
    check_agent_build(&format!("{info};role=desktop;session=1")).unwrap();
}

#[test]
fn other_or_missing_build_is_refused() {
    let e = check_agent_build("computer=X;build=0.1.0-0000000000000000").unwrap_err();
    assert!(e.contains("does not match"), "{e}");
    // The POC agent sends no build field.
    let e = check_agent_build("computer=X;user=Y;agent_version=0.1.0").unwrap_err();
    assert!(e.contains("did not report"), "{e}");
    // A prefix of the right id is not enough.
    let short = &BUILD_ID[..BUILD_ID.len() - 1];
    assert!(check_agent_build(&format!("build={short}")).is_err());
}
