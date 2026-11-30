//! Regression tests for credential redaction in DuckDB session configuration.

use spatial_core::duckdb::{HttpSecret, S3Secret};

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
