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
