use super::{
    refresh::{refresh_slots, region_window},
    resampling,
    storage::{
        OverviewStorage, check_files, has_stored_mask, native_overview_path, owner_description,
        sidecar, verify_external_slots, verify_internal_slots,
    },
};
use crate::raster::{Resampling, options};
use crate::{
    config::gdal::GdalOptions,
    dataset::{Kind, Options, Source},
    gdal_ext::{
        diagnostics::Diagnostics,
        execution::{close, supported_version},
        ffi::{checked_gdal_call, last_null_pointer_err},
        query::{self, inspect_error},
    },
    operation::{Control, Error, ErrorKind, OutputState, Report, Result, Stage},
};
use gdal::Metadata;
use std::{collections::HashSet, ffi::CString};

#[derive(Clone, Copy)]
pub(super) enum Action {
    Build,
    Clear,
    Refresh(Option<[f64; 4]>),
}

#[derive(Debug, Clone)]
pub(super) struct Maintenance {
    target: Source,
    pub(super) storage: OverviewStorage,
    pub(super) levels: Vec<u32>,
    pub(super) bands: Vec<usize>,
    pub(super) resampling: Resampling,
    pub(super) creation: Options,
    pub(super) config: GdalOptions,
}
impl Maintenance {
    pub(super) fn new(target: impl Into<Source>) -> Self {
        Self {
            target: target.into(),
            storage: OverviewStorage::External,
            levels: Vec::new(),
            bands: Vec::new(),
            resampling: Resampling::Nearest,
            creation: Options::default(),
            config: GdalOptions::default(),
        }
    }
    pub(super) fn run(self, action: Action, control: &mut Control<'_>) -> Result<Report> {
        supported_version()?;
        self.target.validate()?;
        if self.target.open_option_value("OVERVIEW_LEVEL").is_some() {
            return Err(Error::invalid(
                "overview maintenance must open the base dataset, without OVERVIEW_LEVEL",
            ));
        }
        self.creation.validate()?;
        control.check()?;
        self.resampling.validate_translate()?;
        if let Action::Refresh(Some(bounds)) = action {
            options::bounds(bounds)?;
        }
        let mut unique = HashSet::new();
        if self
            .levels
            .iter()
            .any(|&v| v <= 1 || v > i32::MAX as u32 || !unique.insert(v))
        {
            return Err(Error::invalid(
                "overview levels must be unique integers in 2..=i32::MAX",
            ));
        }
        if matches!(action, Action::Build) && self.levels.is_empty() {
            return Err(Error::invalid("overview levels are required"));
        }
        let path = self.target.local_path().ok_or_else(|| {
            Error::unsupported("overview maintenance requires a local target path")
        })?;
        check_files(path)?;
        let diagnostics = Diagnostics::enter();
        let scope = self.config.enter();
        // Enforce the declared storage contract even when process configuration requests RRD.
        let storage_scope = GdalOptions::default()
            .set("USE_RRD", "NO")
            .expect("static option")
            .set("HFA_USE_RRD", "NO")
            .expect("static option")
            .enter();
        let mut state = OutputState::NotModified;
        let mut target = None;
        let mut sidecar_output = None;
        let mut mask_output = None;
        let mut external_mask = false;
        let result = (|| {
            target = Some(self.target.open_kind(Kind::Raster)?);
            let dataset = target.as_ref().expect("target open");
            let driver = dataset.driver().short_name();
            if driver != "GTiff" && !(driver == "VRT" && self.storage == OverviewStorage::External)
            {
                return Err(Error::unsupported(
                    "overview maintenance supports GTiff and external VRT overviews",
                ));
            }
            if self.storage == OverviewStorage::Internal
                && dataset
                    .metadata_item("LAYOUT", "IMAGE_STRUCTURE")
                    .as_deref()
                    == Some("COG")
            {
                return Err(Error::unsupported(
                    "internal modification of a COG is refused; create a new COG",
                ));
            }
            if dataset.raster_count() == 0 {
                return Err(Error::invalid("target has no raster bands"));
            }
            if !self.bands.is_empty() {
                let mut selected = self.bands.clone();
                selected.sort_unstable();
                selected.dedup();
                if selected != (1..=dataset.raster_count()).collect::<Vec<_>>() {
                    return Err(Error::unsupported(
                        "these overview drivers require all bands",
                    ));
                }
            }
            let band = dataset.rasterband(1).map_err(inspect_error)?;
            let sizes = (0..band.overview_count().map_err(inspect_error)?)
                .map(|i| {
                    band.overview(i as usize)
                        .map(|b| b.size())
                        .map_err(inspect_error)
                })
                .collect::<Result<Vec<_>>>()?;
            for index in 2..=dataset.raster_count() {
                let band = dataset.rasterband(index).map_err(inspect_error)?;
                let other = (0..band.overview_count().map_err(inspect_error)?)
                    .map(|i| {
                        band.overview(i as usize)
                            .map(|b| b.size())
                            .map_err(inspect_error)
                    })
                    .collect::<Result<Vec<_>>>()?;
                if other != sizes {
                    return Err(Error::unsupported(
                        "overview levels must agree across all bands",
                    ));
                }
            }
            let external = sidecar(path, ".ovr").exists();
            if self.storage == OverviewStorage::Internal && external {
                return Err(Error::unsupported(
                    "external overviews exist; storage location is ambiguous",
                ));
            }
            if self.storage == OverviewStorage::External && !sizes.is_empty() && !external {
                return Err(Error::unsupported(
                    "internal or implicit overviews already exist; storage location is ambiguous",
                ));
            }
            if external && !sizes.is_empty() {
                let overview = band.overview(0).map_err(inspect_error)?;
                let owner = owner_description(&overview)?;
                if !owner.is_empty()
                    && native_overview_path(owner)?.canonicalize().ok() == path.canonicalize().ok()
                {
                    return Err(Error::unsupported(
                        "mixed internal and external overviews are not supported",
                    ));
                }
            }
            let refresh = if let Action::Refresh(bounds) = action {
                if sizes.is_empty() {
                    return Err(Error::invalid("there are no overviews to refresh"));
                }
                let (w, h) = dataset.raster_size();
                let selected: HashSet<_> = self
                    .levels
                    .iter()
                    .map(|&n| (w.div_ceil(n as usize), h.div_ceil(n as usize)))
                    .collect();
                if selected.iter().any(|size| !sizes.contains(size)) {
                    return Err(Error::invalid(
                        "refresh cannot create a missing overview level",
                    ));
                }
                let slots: Vec<_> = sizes
                    .iter()
                    .enumerate()
                    .filter(|(_, size)| selected.is_empty() || selected.contains(size))
                    .map(|(i, _)| i)
                    .collect();
                if self.storage == OverviewStorage::External {
                    verify_external_slots(dataset, &sidecar(path, ".ovr"), &slots, false)?;
                    external_mask =
                        verify_external_slots(dataset, &sidecar(path, ".msk.ovr"), &slots, true)?;
                } else {
                    for n in 1..=dataset.raster_count() {
                        let b = dataset.rasterband(n).map_err(inspect_error)?;
                        verify_internal_slots(&b, path, &slots)?;
                        if has_stored_mask(&b)? {
                            let msk = sidecar(path, ".msk");
                            verify_internal_slots(
                                &b.open_mask_band().map_err(inspect_error)?,
                                if msk.exists() { &msk } else { path },
                                &slots,
                            )?;
                        }
                    }
                }
                let region = bounds
                    .map(|bbox| region_window(dataset, bbox))
                    .transpose()?;
                Some((slots, region))
            } else {
                None
            };
            if let Some((_, Some([x0, y0, x1, y1]))) = &refresh
                && (x0 >= x1 || y0 >= y1)
            {
                return Ok(());
            }
            if self.storage == OverviewStorage::Internal {
                let mut failure = None;
                close(target.take(), Stage::CloseSource, &mut failure);
                if let Some(error) = failure {
                    return Err(error);
                }
                control.check()?;
                state = OutputState::MayHaveChanged;
                target = Some(self.target.open_update(Kind::Raster)?);
            }
            query::invoke(control, |progress| {
                let dataset = target.as_ref().expect("target open");
                query::pulse(progress, 0., c"maintaining overviews")?;
                if let Some((slots, region)) = &refresh {
                    if self.storage == OverviewStorage::External {
                        state = OutputState::MayHaveChanged;
                        sidecar_output = Some(
                            Source::new(sidecar(path, ".ovr"))
                                .allowed_drivers(["GTiff"])
                                .open_update(Kind::Raster)?,
                        );
                        if external_mask {
                            mask_output = Some(
                                Source::new(sidecar(path, ".msk.ovr"))
                                    .allowed_drivers(["GTiff"])
                                    .open_update(Kind::Raster)?,
                            );
                        }
                    }
                    return refresh_slots(
                        dataset,
                        sidecar_output.as_ref(),
                        mask_output.as_ref(),
                        slots,
                        *region,
                        self.resampling,
                        progress,
                    );
                }
                let levels: Vec<i32> = self.levels.iter().map(|&v| v as i32).collect();
                let resampling = CString::new(resampling(self.resampling)).expect("static name");
                let mut list = gdal::cpl::CslStringList::new();
                for value in self.creation.strings() {
                    list.add_string(&value).map_err(inspect_error)?;
                }
                state = OutputState::MayHaveChanged;
                // SAFETY: target, validated level slice, options and callback remain live.
                let result = checked_gdal_call(|| unsafe {
                    gdal_sys::GDALBuildOverviewsEx(
                        dataset.c_dataset(),
                        resampling.as_ptr(),
                        levels.len() as i32,
                        levels.as_ptr(),
                        0,
                        std::ptr::null(),
                        progress.native_callback(),
                        progress.user_data(),
                        list.as_ptr(),
                    )
                });
                let result = match result {
                    Ok(gdal_sys::CPLErr::CE_None) => Ok(()),
                    Ok(_) => Err(Error::native(
                        Stage::Execute,
                        last_null_pointer_err("GDALBuildOverviewsEx"),
                    )),
                    Err(error) => Err(Error::native(Stage::Execute, error)),
                };
                query::finish_progress(progress, result)
            })
        })();
        let mut failure = result.err();
        close(mask_output, Stage::CloseOutput, &mut failure);
        close(sidecar_output, Stage::CloseOutput, &mut failure);
        close(
            target,
            if self.storage == OverviewStorage::Internal {
                Stage::CloseOutput
            } else {
                Stage::CloseSource
            },
            &mut failure,
        );
        if failure.is_none() && diagnostics.failures() != 0 {
            failure = Some(Error::new(
                ErrorKind::Processing,
                Stage::Execute,
                "GDAL reported an overview failure",
            ));
        }
        drop(storage_scope);
        drop(scope);
        let report = diagnostics.take_report();
        if let Some(mut error) = failure {
            error.output_state = state;
            error.report = report;
            Err(error)
        } else {
            Ok(report)
        }
    }
}
