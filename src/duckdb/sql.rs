use super::{Error, Result};

pub(super) fn literal(value: &str) -> Result<String> {
    if value.contains('\0') {
        return Err(Error::invalid_input("SQL values cannot contain NUL"));
    }
    Ok(format!("'{}'", value.replace('\'', "''")))
}

pub(super) fn identifier(value: &str) -> Result<String> {
    if value.is_empty() || value.contains('\0') {
        return Err(Error::invalid_input("empty identifier or embedded NUL"));
    }
    Ok(format!("\"{}\"", value.replace('"', "\"\"")))
}

pub(super) fn path_text(path: &std::path::Path) -> Result<&str> {
    path.to_str().ok_or_else(|| {
        Error::invalid_input("DuckDB requires a UTF-8 path; lossy conversion is not allowed")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sql_quoting_preserves_values_and_rejects_nul() {
        assert_eq!(
            literal("a'; DROP TABLE x;--").unwrap(),
            "'a''; DROP TABLE x;--'"
        );
        assert_eq!(identifier("中文\"列").unwrap(), "\"中文\"\"列\"");
        assert!(literal("a\0b").is_err());
        assert!(identifier("").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_paths_are_rejected_without_lossy_conversion() {
        use crate::control::{ErrorCategory, SpatialError};
        use std::os::unix::ffi::OsStringExt;
        let path =
            std::path::PathBuf::from(std::ffi::OsString::from_vec(b"file-\xff.parquet".to_vec()));
        assert_eq!(
            path_text(&path).unwrap_err().category(),
            ErrorCategory::InvalidInput
        );
    }
}
