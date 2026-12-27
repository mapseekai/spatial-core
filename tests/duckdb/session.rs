//! Public DuckDB error handling and credential redaction.

use std::backtrace::Backtrace;
use std::error::Error as _;
use std::io;

use spatial_core::control::{ErrorCategory, SpatialError};
use spatial_core::duckdb::{HttpSecret, S3Secret, Session, SessionConfig};

#[test]
fn missing_extension_directory_preserves_the_filesystem_cause() {
    let root = tempfile::tempdir().unwrap();
    let config = SessionConfig::new(root.path().join("private-path"), root.path());
    let error = Session::open(config).unwrap_err();
    assert!(error.is_io());
    assert!(!error.is_consumer());
    assert_eq!(error.category(), ErrorCategory::Execution);
    assert!(!error.has_cleanup_failure());
    assert!(!error.is_outcome_unknown());
    assert!(error.stage().is_none());
    assert!(error.sensitive_diagnostic().is_none());
    assert_eq!(error.backtrace().status(), Backtrace::capture().status());
    assert!(!format!("{error} {error:?} {error:#?}").contains("private-path"));
    let cause = error.primary().source().unwrap();
    assert_eq!(
        cause.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::NotFound
    );
}

#[test]
fn missing_extension_and_directory_are_invalid_input() {
    let extensions = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let check = || {
        let config = SessionConfig::new(extensions.path(), scratch.path());
        let error = Session::open(config).unwrap_err();
        assert!(error.is_invalid_input());
        assert!(error.source().is_none());
        assert_eq!(std::fs::read_dir(scratch.path()).unwrap().count(), 0);
    };
    check();
    std::fs::create_dir(extensions.path().join("spatial.duckdb_extension")).unwrap();
    check();
}

#[cfg(unix)]
#[test]
fn extension_symlink_loop_preserves_the_filesystem_cause() {
    let extensions = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let file = extensions.path().join("spatial.duckdb_extension");
    std::os::unix::fs::symlink(&file, &file).unwrap();

    let config = SessionConfig::new(extensions.path(), scratch.path());
    let error = Session::open(config).unwrap_err();
    assert!(error.is_io());
    assert_eq!(error.category(), ErrorCategory::Execution);
    let cause = error
        .primary()
        .source()
        .unwrap()
        .downcast_ref::<io::Error>()
        .unwrap();
    assert_eq!(cause.raw_os_error(), Some(libc::ELOOP));
    assert!(!format!("{error} {error:?} {error:#?}").contains("spatial.duckdb_extension"));
    assert_eq!(std::fs::read_dir(scratch.path()).unwrap().count(), 0);
}

#[test]
fn invalid_extension_file_reaches_the_engine_and_cleans_up_scratch() {
    let extensions = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    std::fs::write(
        extensions.path().join("spatial.duckdb_extension"),
        b"invalid",
    )
    .unwrap();

    let config = SessionConfig::new(extensions.path(), scratch.path());
    let error = Session::open(config).unwrap_err();
    assert!(error.is_engine());
    assert!(error.stage().unwrap().starts_with("extension load"));
    assert_eq!(std::fs::read_dir(scratch.path()).unwrap().count(), 0);
}

#[test]
fn credential_debug_omits_sensitive_fields() {
    let s3 = S3Secret {
        scope: "s3://private-bucket".into(),
        key_id: "private-key-id".into(),
        secret: "private-secret".into(),
        session_token: Some("private-token".into()),
        region: "private-region".into(),
        endpoint: Some("private-endpoint.test".into()),
        path_style: true,
        use_ssl: true,
    };
    let http = HttpSecret {
        scope: "https://private-scope.test".into(),
        headers: vec![("private-header".into(), "Bearer private-token".into())],
    };

    for (name, debug) in [
        ("S3Secret", format!("{s3:?}")),
        ("S3Secret", format!("{s3:#?}")),
        ("HttpSecret", format!("{http:?}")),
        ("HttpSecret", format!("{http:#?}")),
    ] {
        assert!(debug.contains(name));
        assert!(!debug.contains("private-"));
    }
}
