use crate::{
    gdal_ext::query::inspect_error,
    operation::{Error, Result},
};
use gdal::{Dataset, raster::RasterBand};
use std::path::{Path, PathBuf};

/// Explicit location to maintain; no fallback to another storage location.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OverviewStorage {
    /// Read the target and maintain its .ovr sidecar.
    #[default]
    External,
    /// Modify a regular non-COG GeoTIFF in place.
    Internal,
}

pub(super) fn has_stored_mask(band: &RasterBand<'_>) -> Result<bool> {
    let flags = band.mask_flags().map_err(inspect_error)?;
    Ok(!flags.is_all_valid()
        && !flags.is_nodata()
        && !flags.is_alpha()
        && band
            .open_mask_band()
            .map_err(inspect_error)?
            .overview_count()
            .map_err(inspect_error)?
            > 0)
}

pub(super) fn owner_description<'a>(band: &'a RasterBand<'_>) -> Result<&'a std::ffi::CStr> {
    // SAFETY: the description is borrowed from the live parent of this band.
    unsafe {
        let ds = gdal_sys::GDALGetBandDataset(band.c_rasterband());
        if !ds.is_null() {
            let desc = gdal_sys::GDALGetDescription(ds);
            if !desc.is_null() {
                return Ok(std::ffi::CStr::from_ptr(desc));
            }
        }
    }
    Err(Error::unsupported("unknown overview owner"))
}

pub(super) fn native_overview_path(value: &std::ffi::CStr) -> Result<&Path> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(Path::new(std::ffi::OsStr::from_bytes(value.to_bytes())))
    }
    #[cfg(not(unix))]
    {
        value
            .to_str()
            .map(Path::new)
            .map_err(|e| Error::unsupported("invalid native overview filename").with_source(e))
    }
}
pub(super) fn verify_internal_slots(
    base: &RasterBand<'_>,
    path: &Path,
    slots: &[usize],
) -> Result<()> {
    let expected = path
        .canonicalize()
        .map_err(|e| Error::invalid("cannot resolve overview target").with_source(e))?;
    for slot in std::iter::once(0).chain(slots.iter().copied().filter(|&i| i != 0)) {
        let band = base.overview(slot).map_err(inspect_error)?;
        let owner = owner_description(&band)?;
        // GTiff exposes its internal IFDs as unnamed datasets; a named owner must be the target file.
        if !owner.is_empty()
            && native_overview_path(owner)?.canonicalize().ok().as_deref()
                != Some(expected.as_path())
        {
            return Err(Error::unsupported(
                "requested internal overview belongs to an external dataset",
            ));
        }
    }
    Ok(())
}

pub(super) fn verify_external_slots(
    source: &Dataset,
    path: &Path,
    slots: &[usize],
    mask: bool,
) -> Result<bool> {
    let mut found = false;
    for n in 1..=source.raster_count() {
        let band = source.rasterband(n).map_err(inspect_error)?;
        if mask && !has_stored_mask(&band)? {
            continue;
        }
        let mask_band;
        let base = if mask {
            mask_band = band.open_mask_band().map_err(inspect_error)?;
            &mask_band
        } else {
            &band
        };
        let first = base.overview(0).map_err(inspect_error)?;
        let owner = owner_description(&first)?;
        let canonical = path
            .canonicalize()
            .map_err(|_| Error::unsupported("selected external overview sidecar is unavailable"))?;
        if owner.is_empty()
            || native_overview_path(owner)?.canonicalize().ok().as_deref()
                != Some(canonical.as_path())
        {
            return Err(Error::unsupported(
                "overview belongs to a different physical file",
            ));
        }
        // Slot zero is the physical sidecar's base band; later slots must be its own internal IFDs.
        for &slot in slots {
            let logical = base.overview(slot).map_err(inspect_error)?;
            if slot != 0 {
                let physical = first.overview(slot - 1).map_err(inspect_error)?;
                let parent = owner_description(&physical)?;
                // SAFETY: both borrowed bands are held by the live source.
                if unsafe { logical.c_rasterband() != physical.c_rasterband() }
                    || (!parent.is_empty() && parent != owner)
                {
                    return Err(Error::unsupported(
                        "overview slot is not internal to the selected sidecar",
                    ));
                }
            }
            if mask && logical.size() != band.overview(slot).map_err(inspect_error)?.size() {
                return Err(Error::unsupported(
                    "overview mask geometry differs from its data slot",
                ));
            }
        }
        found = true;
    }
    Ok(found)
}

pub(super) fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}
pub(super) fn check_files(path: &Path) -> Result<()> {
    for path in [
        path.to_path_buf(),
        sidecar(path, ".ovr"),
        sidecar(path, ".aux.xml"),
        sidecar(path, ".ovr.aux.xml"),
        sidecar(path, ".msk"),
        sidecar(path, ".msk.ovr"),
        sidecar(path, ".msk.aux.xml"),
        sidecar(path, ".msk.ovr.aux.xml"),
    ] {
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) => {
                if !metadata.is_file() || metadata.file_type().is_symlink() {
                    return Err(Error::unsupported(
                        "overview target and sidecars must be regular, non-symlink files",
                    ));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    if metadata.nlink() > 1 {
                        return Err(Error::unsupported(
                            "hard-linked overview targets or sidecars are ambiguous",
                        ));
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(
                    Error::invalid("cannot inspect overview file ownership").with_source(error)
                );
            }
        }
    }
    Ok(())
}
