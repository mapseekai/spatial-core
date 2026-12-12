use super::{PixelType, RasterBandSchema, RasterStorage};
use crate::{
    postgis::{PostGisError, Result as PostGisResult},
    raster::tiling::TileWindow,
};
use anyhow::{Context, Result, anyhow};
use gdal::{Dataset, raster::RasterBand};

const WKB_NDR_LITTLE_ENDIAN: u8 = 1;
const WKB_RASTER_HEADER_BYTES: usize = 61;
const BAND_FLAG_OFFLINE: u8 = 0x80;
const BAND_FLAG_HAS_NODATA: u8 = 0x40;

const PT_8BUI: u8 = 4;
const PT_16BSI: u8 = 5;
const PT_16BUI: u8 = 6;
const PT_32BSI: u8 = 7;
const PT_32BUI: u8 = 8;
const PT_32BF: u8 = 10;
const PT_64BF: u8 = 11;

const HEX: &[u8; 16] = b"0123456789abcdef";

#[inline]
fn push_hex_byte(out: &mut Vec<u8>, byte: u8) {
    out.push(HEX[(byte >> 4) as usize]);
    out.push(HEX[(byte & 0x0f) as usize]);
}

#[inline]
fn push_hex_slice(out: &mut Vec<u8>, bytes: &[u8]) {
    for &byte in bytes {
        push_hex_byte(out, byte);
    }
}

fn validate_band_nodata(t: PixelType, nodata: Option<f64>) -> PostGisResult<()> {
    if let Some(value) = nodata {
        let valid = match t {
            PixelType::UInt8 => {
                value.is_finite() && value.fract() == 0.0 && (0.0..=u8::MAX as f64).contains(&value)
            }
            PixelType::UInt16 => {
                value.is_finite()
                    && value.fract() == 0.0
                    && (0.0..=u16::MAX as f64).contains(&value)
            }
            PixelType::UInt32 => {
                value.is_finite()
                    && value.fract() == 0.0
                    && (0.0..=u32::MAX as f64).contains(&value)
            }
            PixelType::Int16 => {
                value.is_finite()
                    && value.fract() == 0.0
                    && (i16::MIN as f64..=i16::MAX as f64).contains(&value)
            }
            PixelType::Int32 => {
                value.is_finite()
                    && value.fract() == 0.0
                    && (i32::MIN as f64..=i32::MAX as f64).contains(&value)
            }
            PixelType::Float32 => !value.is_finite() || f64::from(value as f32) == value,
            PixelType::Float64 => true,
        };
        if !valid {
            return Err(PostGisError::invalid_input(format!(
                "NoData value {value} does not fit band type {t:?}"
            )));
        }
    }
    Ok(())
}

fn pixtype_code(t: PixelType) -> u8 {
    match t {
        PixelType::UInt8 => PT_8BUI,
        PixelType::Int16 => PT_16BSI,
        PixelType::UInt16 => PT_16BUI,
        PixelType::Int32 => PT_32BSI,
        PixelType::UInt32 => PT_32BUI,
        PixelType::Float32 => PT_32BF,
        PixelType::Float64 => PT_64BF,
    }
}

fn push_nodata_hex(out: &mut Vec<u8>, t: PixelType, nodata: Option<f64>) {
    match t {
        PixelType::UInt8 => push_hex_byte(out, nodata.map_or(0u8, |v| v as u8)),
        PixelType::Int16 => push_hex_slice(out, &nodata.map_or(0i16, |v| v as i16).to_le_bytes()),
        PixelType::UInt16 => push_hex_slice(out, &nodata.map_or(0u16, |v| v as u16).to_le_bytes()),
        PixelType::Int32 => push_hex_slice(out, &nodata.map_or(0i32, |v| v as i32).to_le_bytes()),
        PixelType::UInt32 => push_hex_slice(out, &nodata.map_or(0u32, |v| v as u32).to_le_bytes()),
        PixelType::Float32 => push_hex_slice(out, &nodata.map_or(0f32, |v| v as f32).to_le_bytes()),
        PixelType::Float64 => push_hex_slice(out, &nodata.unwrap_or(0f64).to_le_bytes()),
    }
}

fn write_indb_pixels_hex(
    out: &mut Vec<u8>,
    band: &RasterBand<'_>,
    band_type: PixelType,
    window: TileWindow,
) -> Result<()> {
    let origin = (window.x_off as isize, window.y_off as isize);
    let size = (window.width, window.height);
    match band_type {
        PixelType::UInt8 => {
            let buffer = band
                .read_as::<u8>(origin, size, size, None)
                .context("failed to read raster window")?;
            push_hex_slice(out, buffer.data());
        }
        PixelType::Int16 => {
            let buffer = band
                .read_as::<i16>(origin, size, size, None)
                .context("failed to read raster window")?;
            for &pixel in buffer.data() {
                push_hex_slice(out, &pixel.to_le_bytes());
            }
        }
        PixelType::UInt16 => {
            let buffer = band
                .read_as::<u16>(origin, size, size, None)
                .context("failed to read raster window")?;
            for &pixel in buffer.data() {
                push_hex_slice(out, &pixel.to_le_bytes());
            }
        }
        PixelType::Int32 => {
            let buffer = band
                .read_as::<i32>(origin, size, size, None)
                .context("failed to read raster window")?;
            for &pixel in buffer.data() {
                push_hex_slice(out, &pixel.to_le_bytes());
            }
        }
        PixelType::UInt32 => {
            let buffer = band
                .read_as::<u32>(origin, size, size, None)
                .context("failed to read raster window")?;
            for &pixel in buffer.data() {
                push_hex_slice(out, &pixel.to_le_bytes());
            }
        }
        PixelType::Float32 => {
            let buffer = band
                .read_as::<f32>(origin, size, size, None)
                .context("failed to read raster window")?;
            for &pixel in buffer.data() {
                push_hex_slice(out, &pixel.to_le_bytes());
            }
        }
        PixelType::Float64 => {
            let buffer = band
                .read_as::<f64>(origin, size, size, None)
                .context("failed to read raster window")?;
            for &pixel in buffer.data() {
                push_hex_slice(out, &pixel.to_le_bytes());
            }
        }
    }
    Ok(())
}

struct Band<'a> {
    source: RasterBand<'a>,
    schema: RasterBandSchema,
}

pub(super) struct TileEncoder<'a> {
    storage: &'a RasterStorage,
    bands: Vec<Band<'a>>,
    fixed_wkb_bytes: usize,
    pixel_bytes: usize,
    read_pixel_bytes: usize,
}

fn record_limit() -> PostGisError {
    PostGisError::resource_limit(
        "raster peak encoding exceeds record budget; select smaller tiles".into(),
    )
}

impl<'a> TileEncoder<'a> {
    pub(super) fn try_new(dataset: &'a Dataset, storage: &'a RasterStorage) -> PostGisResult<Self> {
        let band_count = dataset.raster_count();
        if band_count == 0
            || band_count > u16::MAX as usize
            || (matches!(storage, RasterStorage::OutDb { .. }) && band_count > 128)
        {
            return Err(PostGisError::invalid_input(
                "band count exceeds raster WKB limits".into(),
            ));
        }
        let mut bands = Vec::with_capacity(band_count);
        let mut pixel_bytes = 0;
        let mut read_pixel_bytes = 0;
        for index in 1..=band_count {
            let source = dataset
                .rasterband(index)
                .map_err(|e| PostGisError::from_source(0, e))?;
            let pixel_type = PixelType::from_gdal(source.band_type())?;
            let nodata = source.no_data_value();
            validate_band_nodata(pixel_type, nodata)?;
            let bytes = pixel_type.bytes();
            pixel_bytes += bytes;
            read_pixel_bytes = read_pixel_bytes.max(bytes);
            bands.push(Band {
                source,
                schema: RasterBandSchema { pixel_type, nodata },
            });
        }
        let mut fixed_wkb_bytes = WKB_RASTER_HEADER_BYTES + band_count + pixel_bytes;
        if let RasterStorage::OutDb { server_path } = storage {
            // Each reference has one band index and a NUL terminator.
            fixed_wkb_bytes = server_path
                .len()
                .checked_add(2)
                .and_then(|n| n.checked_mul(band_count))
                .and_then(|n| n.checked_add(fixed_wkb_bytes))
                .ok_or_else(record_limit)?;
            pixel_bytes = 0;
            read_pixel_bytes = 0;
        }
        Ok(Self {
            storage,
            bands,
            fixed_wkb_bytes,
            pixel_bytes,
            read_pixel_bytes,
        })
    }

    pub(super) fn band_schema(&self) -> Vec<RasterBandSchema> {
        self.bands.iter().map(|band| band.schema.clone()).collect()
    }

    pub(super) fn checked_len(
        &self,
        window: TileWindow,
        max_record_bytes: usize,
    ) -> PostGisResult<usize> {
        let length = || {
            let pixels = window.width.checked_mul(window.height)?;
            let wkb_len = pixels
                .checked_mul(self.pixel_bytes)?
                .checked_add(self.fixed_wkb_bytes)?;
            let encoded_len = wkb_len.checked_mul(2)?.checked_add(1)?;
            let largest_band_buffer = pixels.checked_mul(self.read_pixel_bytes)?;
            let peak_bytes = encoded_len.checked_add(largest_band_buffer)?;
            (peak_bytes <= max_record_bytes).then_some(encoded_len)
        };
        length().ok_or_else(record_limit)
    }

    // PostGIS raster accepts hex WKB through raster_in and has no binary receive function.
    pub(super) fn encode(
        &self,
        srid: i32,
        geo_transform: [f64; 6],
        window: TileWindow,
        encoded_len: usize,
    ) -> Result<Vec<u8>> {
        let width_u16 = u16::try_from(window.width)
            .map_err(|_| anyhow!("window width exceeds u16: {}", window.width))?;
        let height_u16 = u16::try_from(window.height)
            .map_err(|_| anyhow!("window height exceeds u16: {}", window.height))?;

        let ip_x = geo_transform[0]
            + geo_transform[1] * (window.x_off as f64)
            + geo_transform[2] * (window.y_off as f64);
        let ip_y = geo_transform[3]
            + geo_transform[4] * (window.x_off as f64)
            + geo_transform[5] * (window.y_off as f64);

        let mut row = Vec::with_capacity(encoded_len);
        // PostGIS RFC2 Raster WKB header (61 bytes, little-endian).
        push_hex_byte(&mut row, WKB_NDR_LITTLE_ENDIAN);
        push_hex_slice(&mut row, &0u16.to_le_bytes()); // version
        push_hex_slice(&mut row, &(self.bands.len() as u16).to_le_bytes());
        push_hex_slice(&mut row, &geo_transform[1].to_le_bytes()); // scaleX
        push_hex_slice(&mut row, &geo_transform[5].to_le_bytes()); // scaleY
        push_hex_slice(&mut row, &ip_x.to_le_bytes());
        push_hex_slice(&mut row, &ip_y.to_le_bytes());
        push_hex_slice(&mut row, &geo_transform[2].to_le_bytes()); // skewX
        push_hex_slice(&mut row, &geo_transform[4].to_le_bytes()); // skewY
        push_hex_slice(&mut row, &srid.to_le_bytes());
        push_hex_slice(&mut row, &width_u16.to_le_bytes());
        push_hex_slice(&mut row, &height_u16.to_le_bytes());

        let offline_flag = if matches!(self.storage, RasterStorage::OutDb { .. }) {
            BAND_FLAG_OFFLINE
        } else {
            0
        };
        for (index, band) in self.bands.iter().enumerate() {
            let RasterBandSchema { pixel_type, nodata } = band.schema;
            let flags = pixtype_code(pixel_type)
                | offline_flag
                | if nodata.is_some() {
                    BAND_FLAG_HAS_NODATA
                } else {
                    0
                };
            push_hex_byte(&mut row, flags);
            push_nodata_hex(&mut row, pixel_type, nodata);
            match self.storage {
                RasterStorage::InDb => {
                    write_indb_pixels_hex(&mut row, &band.source, pixel_type, window)?
                }
                RasterStorage::OutDb { server_path } => {
                    push_hex_byte(&mut row, index as u8);
                    push_hex_slice(&mut row, server_path.as_bytes());
                    push_hex_byte(&mut row, 0);
                }
            }
        }
        row.push(b'\n');

        anyhow::ensure!(row.len() == encoded_len, "encoded raster WKB size mismatch");
        Ok(row)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_hex(hex: &[u8]) -> Vec<u8> {
        hex.as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| {
                let s = std::str::from_utf8(&pair).expect("valid ascii hex");
                u8::from_str_radix(s, 16).expect("valid hex byte")
            })
            .collect()
    }

    #[test]
    fn nodata_must_fit_the_exact_band_representation() {
        assert!(validate_band_nodata(PixelType::UInt8, Some(256.)).is_err());
        assert!(validate_band_nodata(PixelType::Int16, Some(0.5)).is_err());
        assert!(validate_band_nodata(PixelType::Float32, Some(0.1)).is_err());
        assert!(validate_band_nodata(PixelType::Float32, Some(f64::NAN)).is_ok());
        assert!(validate_band_nodata(PixelType::Float64, Some(0.1)).is_ok());
    }

    #[test]
    fn raster_wkb_writes_full_width_placeholder_when_nodata_is_absent() -> Result<()> {
        let driver = gdal::DriverManager::get_driver_by_name("MEM")?;
        let dataset = driver.create_with_band_type::<u16, _>("", 2, 1, 2)?;
        dataset.rasterband(1)?.write(
            (0, 0),
            (2, 1),
            &mut gdal::raster::Buffer::new((2, 1), vec![0x1122u16, 0x3344u16]),
        )?;
        dataset.rasterband(2)?.write(
            (0, 0),
            (2, 1),
            &mut gdal::raster::Buffer::new((2, 1), vec![1u16, 2u16]),
        )?;
        dataset.rasterband(2)?.set_no_data_value(Some(65535.))?;

        let window = TileWindow {
            x_off: 0,
            y_off: 0,
            width: 2,
            height: 1,
        };
        let encoder = TileEncoder::try_new(&dataset, &RasterStorage::InDb)?;
        let row_bytes = 151;
        let largest_band_buffer = 4;
        let peak_bytes = row_bytes + largest_band_buffer;
        assert!(matches!(
            encoder.checked_len(window, peak_bytes - 1),
            Err(error) if error.is_resource_limit()
        ));
        let encoded_len = encoder.checked_len(window, peak_bytes)?;
        assert_eq!(encoded_len, row_bytes);
        let row = encoder.encode(4326, [10., 0.5, 0., 20., 0., -0.5], window, encoded_len)?;
        assert_eq!(row.last(), Some(&b'\n'));
        let wkb = decode_hex(&row[..row.len() - 1]);
        // 61 (header) + 2 * (1 flag + 2 nodata + 4 pixels)
        assert_eq!(wkb.len(), 75);
        assert_eq!(wkb[0], WKB_NDR_LITTLE_ENDIAN);
        assert_eq!(u16::from_le_bytes(wkb[3..5].try_into().unwrap()), 2);
        // Band 1: no nodata -> full 2-byte zero placeholder before pixels.
        assert_eq!(wkb[61], PT_16BUI);
        assert_eq!(&wkb[62..64], &[0, 0]);
        assert_eq!(u16::from_le_bytes(wkb[64..66].try_into().unwrap()), 0x1122);
        assert_eq!(u16::from_le_bytes(wkb[66..68].try_into().unwrap()), 0x3344);
        // Band 2: has nodata 65535 -> flag includes BAND_FLAG_HAS_NODATA.
        assert_eq!(wkb[68], PT_16BUI | BAND_FLAG_HAS_NODATA);
        assert_eq!(u16::from_le_bytes(wkb[69..71].try_into().unwrap()), 65535);
        assert_eq!(u16::from_le_bytes(wkb[71..73].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(wkb[73..75].try_into().unwrap()), 2);
        Ok(())
    }
}
