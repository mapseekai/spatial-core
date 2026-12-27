use super::{CoordinateDimension, GeometryColumn};
use crate::postgis::{PostGisError, Result};

struct Parser<'a> {
    input: &'a [u8],
    output: Vec<u8>,
}

impl<'a> Parser<'a> {
    fn take(&mut self, size: usize) -> Result<&'a [u8]> {
        if self.input.len() < size {
            return Err(invalid());
        }
        let (bytes, rest) = self.input.split_at(size);
        self.input = rest;
        Ok(bytes)
    }
    fn number(&mut self, little: bool) -> Result<u32> {
        let bytes: [u8; 4] = self.take(4)?.try_into().map_err(|_| invalid())?;
        Ok(if little {
            u32::from_le_bytes(bytes)
        } else {
            u32::from_be_bytes(bytes)
        })
    }
    fn geometry(
        &mut self,
        expected_kind: u32,
        dimension: CoordinateDimension,
        srid: Option<i32>,
    ) -> Result<()> {
        let endian = *self.take(1)?.first().ok_or_else(invalid)?;
        if endian > 1 {
            return Err(invalid());
        }
        let little = endian == 1;
        let encoded = self.number(little)?;
        if encoded & 0x10000000 != 0 {
            return Err(invalid());
        }
        let raw = encoded & 0x0fffffff;
        let iso = raw / 1000;
        let kind = raw % 1000;
        let flags = (encoded & 0xc0000000)
            | match iso {
                0 => 0,
                1 => 0x80000000,
                2 => 0x40000000,
                3 => 0xc0000000,
                _ => return Err(invalid()),
            };
        if kind != expected_kind || flags != dimension.flags() {
            return Err(invalid());
        }
        if encoded & 0x20000000 != 0 {
            self.number(little)?;
        }
        self.output.push(1);
        self.output.extend_from_slice(
            &(kind | flags | if srid.is_some() { 0x20000000 } else { 0 }).to_le_bytes(),
        );
        if let Some(srid) = srid {
            self.output.extend_from_slice(&srid.to_le_bytes());
        }
        match kind {
            1 => self.points(1, dimension, little)?,
            2 => {
                let count = self.number(little)?;
                self.output.extend_from_slice(&count.to_le_bytes());
                self.points(count, dimension, little)?;
            }
            3 => {
                let rings = self.number(little)?;
                self.output.extend_from_slice(&rings.to_le_bytes());
                if rings as usize > self.input.len() / 4 {
                    return Err(invalid());
                }
                for _ in 0..rings {
                    let count = self.number(little)?;
                    self.output.extend_from_slice(&count.to_le_bytes());
                    self.points(count, dimension, little)?;
                }
            }
            4..=6 => {
                let count = self.number(little)?;
                self.output.extend_from_slice(&count.to_le_bytes());
                if count as usize > self.input.len() / 5 {
                    return Err(invalid());
                }
                for _ in 0..count {
                    self.geometry(kind - 3, dimension, None)?;
                }
            }
            _ => return Err(invalid()),
        }
        Ok(())
    }
    fn points(&mut self, count: u32, dimension: CoordinateDimension, little: bool) -> Result<()> {
        let bytes = (count as usize)
            .checked_mul(dimension.axes())
            .and_then(|n| n.checked_mul(8))
            .ok_or_else(invalid)?;
        let coordinates = self.take(bytes)?;
        if little {
            self.output.extend_from_slice(coordinates);
        } else {
            for &ordinate in coordinates.as_chunks::<8>().0 {
                self.output
                    .extend_from_slice(&u64::from_be_bytes(ordinate).to_le_bytes());
            }
        }
        Ok(())
    }
}

fn invalid() -> PostGisError {
    PostGisError::invalid_input("WKB does not match geometry kind, dimensions or length".into())
}

pub(crate) fn encode(wkb: &[u8], column: &GeometryColumn) -> Result<Vec<u8>> {
    let mut parser = Parser {
        input: wkb,
        output: Vec::with_capacity(wkb.len() + 4),
    };
    parser.geometry(column.kind.number(), column.dimension, Some(column.srid))?;
    if !parser.input.is_empty() {
        return Err(invalid());
    }
    Ok(parser.output)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn iso_multipoint_dimensions_and_lengths_are_checked() -> anyhow::Result<()> {
        for (wkt, dimension) in [
            ("MULTIPOINT ((1 2))", CoordinateDimension::Xy),
            ("MULTIPOINT Z ((1 2 3))", CoordinateDimension::Xyz),
            ("MULTIPOINT M ((1 2 3))", CoordinateDimension::Xym),
            ("MULTIPOINT ZM ((1 2 3 4))", CoordinateDimension::Xyzm),
        ] {
            let wkb = gdal::vector::Geometry::from_wkt(wkt)?.wkb()?;
            let column = GeometryColumn::try_new(
                "geom",
                super::super::GeometryKind::MultiPoint,
                dimension,
                4326,
            )?;
            let encoded = encode(&wkb, &column)?;
            assert_eq!(encoded[0], 1);
            let header_type = u32::from_le_bytes(encoded[1..5].try_into()?);
            assert_eq!(header_type, 4 | dimension.flags() | 0x20000000);
            assert_eq!(i32::from_le_bytes(encoded[5..9].try_into()?), 4326);
            assert!(encode(&wkb[..wkb.len() - 1], &column).is_err());
        }
        Ok(())
    }

    #[test]
    fn linestring_normalizes_each_ordinate_and_requires_exact_length() -> anyhow::Result<()> {
        for (iso, dimension) in [
            (2_u32, CoordinateDimension::Xy),
            (1002, CoordinateDimension::Xyz),
            (2002, CoordinateDimension::Xym),
            (3002, CoordinateDimension::Xyzm),
        ] {
            let column = GeometryColumn::try_new(
                "geom",
                super::super::GeometryKind::LineString,
                dimension,
                4326,
            )?;
            let mut little = vec![1];
            let mut big = vec![0];
            little.extend(iso.to_le_bytes());
            big.extend(iso.to_be_bytes());
            little.extend(2_u32.to_le_bytes());
            big.extend(2_u32.to_be_bytes());
            for index in 0..2 * dimension.axes() {
                let value = index as f64 - 2.25;
                little.extend(value.to_le_bytes());
                big.extend(value.to_be_bytes());
            }
            let encoded = encode(&little, &column)?;
            assert_eq!(&encoded[9..], &little[5..]);
            assert_eq!(encode(&big, &column)?, encoded);
            assert!(
                encode(&big[..big.len() - 1], &column)
                    .unwrap_err()
                    .is_invalid_input()
            );
            big.push(0);
            assert!(encode(&big, &column).unwrap_err().is_invalid_input());
            little[5..9].copy_from_slice(&u32::MAX.to_le_bytes());
            assert!(encode(&little, &column).unwrap_err().is_invalid_input());
        }
        Ok(())
    }
}
