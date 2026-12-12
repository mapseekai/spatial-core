//! Explicit GDAL configuration. Import workers restore thread-local overrides.
use crate::control::{ErrorCategory, SpatialError};
use gdal::config::set_config_option;
use gdal::errors::GdalError;
use std::{
    backtrace::Backtrace,
    ffi::{CStr, CString, NulError},
    fmt, io,
    marker::PhantomData,
    path::Path,
    rc::Rc,
};

/// Failure while validating or applying explicit GDAL configuration.
///
/// Keys and values rejected during option validation are discarded. The cause
/// of a filesystem or driver failure is available through [`std::error::Error::source`].
#[must_use]
pub struct ConfigError {
    kind: Kind,
    backtrace: Backtrace,
}

enum Kind {
    InvalidOption(&'static str),
    EmbeddedNul(NulError),
    FileProbe(io::Error),
    Gdal(GdalError),
}

impl ConfigError {
    fn new(kind: Kind) -> Self {
        Self {
            kind,
            backtrace: Backtrace::capture(),
        }
    }

    fn invalid(message: &'static str) -> Self {
        Self::new(Kind::InvalidOption(message))
    }

    fn option_nul() -> Self {
        Self::invalid("GDAL option contains an embedded NUL byte")
    }

    fn from_gdal(error: GdalError) -> Self {
        match error {
            GdalError::FfiNulError(_) => Self::option_nul(),
            error => Self::new(Kind::Gdal(error)),
        }
    }

    /// Trace at the failure site, when enabled by the Rust runtime.
    pub fn backtrace(&self) -> &Backtrace {
        &self.backtrace
    }

    /// Whether an option or the encoding of a path failed validation.
    #[must_use]
    pub fn is_invalid_option(&self) -> bool {
        matches!(self.kind, Kind::InvalidOption(_))
    }

    /// Whether converting a file path to a C string encountered NUL.
    #[must_use]
    pub fn is_embedded_nul(&self) -> bool {
        matches!(self.kind, Kind::EmbeddedNul(_))
    }

    /// Whether the filesystem probe failed before GDAL could load a file.
    #[must_use]
    pub fn is_file_probe(&self) -> bool {
        matches!(self.kind, Kind::FileProbe(_))
    }

    /// Whether GDAL rejected a configuration call.
    #[must_use]
    pub fn is_gdal(&self) -> bool {
        matches!(self.kind, Kind::Gdal(_))
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            Kind::InvalidOption(reason) => write!(f, "invalid GDAL configuration: {reason}"),
            Kind::EmbeddedNul(_) => f.write_str("GDAL configuration path contains NUL"),
            Kind::FileProbe(_) => f.write_str("cannot inspect GDAL configuration file"),
            Kind::Gdal(_) => f.write_str("GDAL configuration failed"),
        }
    }
}

impl fmt::Debug for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ConfigError")
            .field(&format_args!("{self}"))
            .finish()
    }
}

impl std::error::Error for ConfigError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.kind {
            Kind::InvalidOption(_) => None,
            Kind::EmbeddedNul(e) => Some(e),
            Kind::FileProbe(e) => Some(e),
            Kind::Gdal(e) => Some(e),
        }
    }
}

impl From<NulError> for ConfigError {
    fn from(error: NulError) -> Self {
        Self::new(Kind::EmbeddedNul(error))
    }
}

impl SpatialError for ConfigError {
    fn category(&self) -> ErrorCategory {
        match &self.kind {
            Kind::InvalidOption(_) | Kind::EmbeddedNul(_) => ErrorCategory::InvalidInput,
            Kind::FileProbe(error) if error.kind() == io::ErrorKind::InvalidInput => {
                ErrorCategory::InvalidInput
            }
            Kind::Gdal(_) | Kind::FileProbe(_) => ErrorCategory::Execution,
        }
    }
}

/// Result returned by GDAL configuration helpers.
pub type Result<T> = std::result::Result<T, ConfigError>;

/// Explicit input options, including credentials. Debug never prints values.
#[derive(Clone, Default)]
pub struct GdalOptions(Vec<(CString, CString)>);

impl std::fmt::Debug for GdalOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GdalOptions")
            .field(
                "keys",
                &self.0.iter().map(|(key, _)| key).collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl GdalOptions {
    /// Add an option for the input worker's lifetime and return the updated options.
    ///
    /// Use [`Self::try_set`] to keep the options available after a validation error.
    ///
    /// # Errors
    /// Returns an [invalid option error](ConfigError::is_invalid_option) for an empty key or an embedded NUL
    /// byte in the key or value. The error omits the key and value.
    pub fn set(mut self, key: &str, value: &str) -> Result<Self> {
        self.try_set(key, value)?;
        Ok(self)
    }

    /// Add a validated option in place. A later setting of the same key takes precedence.
    ///
    /// # Examples
    ///
    /// ```
    /// use spatial_core::config::gdal::GdalOptions;
    /// # fn main() -> spatial_core::config::gdal::Result<()> {
    /// let mut options = GdalOptions::default();
    /// options.try_set("GDAL_HTTP_TIMEOUT", "15")?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// Returns an [invalid option error](ConfigError::is_invalid_option) for an empty key or an embedded NUL
    /// byte. The error omits the key and value. Existing options remain intact.
    pub fn try_set(&mut self, key: &str, value: &str) -> Result<()> {
        if key.is_empty() {
            return Err(ConfigError::invalid("GDAL option key is empty"));
        }
        let option = |text: &str| CString::new(text).map_err(|_| ConfigError::option_nul());
        self.0.push((option(key)?, option(value)?));
        Ok(())
    }

    pub(crate) fn enter(&self) -> ThreadOptions {
        let mut guard = ThreadOptions {
            original: Vec::new(),
            _thread: PhantomData,
        };
        for (key, value) in &self.0 {
            guard.set(key, value);
        }
        for key in [c"GDAL_HTTP_TIMEOUT", c"GDAL_HTTP_CONNECTTIMEOUT"] {
            // SAFETY: static key; NULL asks whether any thread/global/env value exists.
            if unsafe { gdal_sys::CPLGetConfigOption(key.as_ptr(), std::ptr::null()) }.is_null() {
                guard.set(key, c"30");
            }
        }
        guard
    }
}

pub(crate) struct ThreadOptions {
    original: Vec<(CString, Option<CString>)>,
    // Restoration must happen on the same native thread, including unwinding.
    _thread: PhantomData<Rc<()>>,
}

impl ThreadOptions {
    fn set(&mut self, key: &CStr, value: &CStr) {
        // SAFETY: strings outlive calls; GDAL owns the old value and copies the new one.
        let old = unsafe {
            let ptr = gdal_sys::CPLGetThreadLocalConfigOption(key.as_ptr(), std::ptr::null());
            let old = (!ptr.is_null()).then(|| CStr::from_ptr(ptr).to_owned());
            gdal_sys::CPLSetThreadLocalConfigOption(key.as_ptr(), value.as_ptr());
            old
        };
        self.original.push((key.to_owned(), old));
    }
}

impl Drop for ThreadOptions {
    fn drop(&mut self) {
        for (key, value) in self.original.iter().rev() {
            // SAFETY: the saved strings are alive; NULL removes the local override.
            unsafe {
                gdal_sys::CPLSetThreadLocalConfigOption(
                    key.as_ptr(),
                    value.as_ref().map_or(std::ptr::null(), |v| v.as_ptr()),
                );
            }
        }
    }
}

/// Apply the supplied process-wide GDAL options in order during application initialization.
///
/// Options applied before an error remain in effect.
///
/// # Errors
/// Returns an [invalid option error](ConfigError::is_invalid_option) for an embedded NUL byte in a key or
/// value. This error omits the key and value.
pub fn apply_gdal_options(options: &[(&str, &str)]) -> Result<()> {
    for (key, value) in options {
        set_config_option(key, value).map_err(ConfigError::from_gdal)?;
    }
    Ok(())
}

/// Load a GDAL configuration file (`.ini` format) using GDAL's native
/// `CPLLoadConfigOptionsFromFile`.
///
/// This sets **process-global** config options and path-scoped credentials
/// so that all threads (including Temporal activity worker threads) can
/// access S3/MinIO via `/vsis3/` without per-thread credential setup.
///
/// The `.ini` file supports `[configoptions]` for global GDAL options and
/// `[credentials]` with `[.bucket]` subsections for per-path S3 credentials.
/// See <https://gdal.org/en/stable/user/configoptions.html>.
///
/// `override_env` controls whether file-based values override environment
/// variables (`true`) or not (`false`).
///
/// # Errors
/// Missing files are skipped. Other filesystem probe errors are returned as
/// [file probe failures](ConfigError::is_file_probe). Existing paths must be valid UTF-8 without NUL bytes.
pub fn load_config_file(path: &Path, override_env: bool) -> Result<()> {
    if !path
        .try_exists()
        .map_err(|error| ConfigError::new(Kind::FileProbe(error)))?
    {
        tracing::warn!(
            path = %path.display(),
            "GDAL config file not found, skipping"
        );
        return Ok(());
    }

    let c_path = CString::new(
        path.to_str()
            .ok_or_else(|| ConfigError::invalid("GDAL config file path is not valid UTF-8"))?,
    )?;

    // SAFETY: the NUL-terminated path remains alive throughout the synchronous load.
    unsafe {
        gdal_sys::CPLLoadConfigOptionsFromFile(c_path.as_ptr(), override_env as i32);
    }

    tracing::info!(
        path = %path.display(),
        override_env,
        "GDAL config file loaded (process-global)"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_place_options_can_be_retried_after_validation_fails() -> anyhow::Result<()> {
        let key = "SPATIAL_CORE_TEST_OPTION_RETRY";
        let mut options = GdalOptions::default().set(key, "initial")?;
        for (key, value) in [("", "x"), ("a\0b", "x"), (key, "x\0y")] {
            assert_eq!(
                options.try_set(key, value).unwrap_err().category(),
                ErrorCategory::InvalidInput
            );
        }
        {
            let _scope = options.enter();
            assert_eq!(
                gdal::config::get_thread_local_config_option(key, "")?,
                "initial"
            );
        }
        options.try_set(key, "updated")?;
        let _scope = options.enter();
        assert_eq!(
            gdal::config::get_thread_local_config_option(key, "")?,
            "updated"
        );
        Ok(())
    }

    #[test]
    fn worker_options_restore_after_unwind_and_do_not_expose_values() -> anyhow::Result<()> {
        let key = "SPATIAL_CORE_TEST_PRIVATE";
        gdal::config::set_thread_local_config_option(key, "original")?;
        let options = GdalOptions::default().set(key, "secret")?;
        assert!(!format!("{options:?}").contains("secret"));
        let panic = std::panic::catch_unwind(|| {
            let _scope = options.enter();
            assert_eq!(
                gdal::config::get_thread_local_config_option(key, "").unwrap(),
                "secret"
            );
            panic!("exercise restoration");
        })
        .expect_err("the test must trigger unwinding");
        if panic.downcast_ref::<&str>() != Some(&"exercise restoration") {
            std::panic::resume_unwind(panic);
        }
        assert_eq!(
            gdal::config::get_thread_local_config_option(key, "")?,
            "original"
        );
        gdal::config::clear_thread_local_config_option(key)?;
        {
            let _scope = options.enter();
        }
        assert_eq!(
            gdal::config::get_thread_local_config_option(key, "missing")?,
            "missing"
        );
        let err = GdalOptions::default().set("", "value").unwrap_err();
        assert_eq!(err.category(), ErrorCategory::InvalidInput);
        Ok(())
    }
}
