//! Pure-Rust decoder for NOAA MRMS `MultiSensor_QPE_01H_Pass2_00.00` GRIB2 files.
//!
//! MRMS Pass2 hourly QPE grids use GRIB2 Edition 2 with:
//! - Grid Definition Template 3.0 (regular latitude/longitude grid)
//! - Data Representation Template 5.41 (PNG packing, or `nbits == 0` constant field)
//!
//! This module streams PNG scanlines row-by-row over `flate2::read::ZlibDecoder`,
//! keeping peak memory to two scanlines (~30 KiB for the 7000×3500 CONUS grid)
//! and requiring zero C dependencies.

use anyhow::{Result, anyhow, bail, ensure};
use flate2::read::{GzDecoder, ZlibDecoder};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Read;
use time::{Date, Month, OffsetDateTime, PrimitiveDateTime, Time};

/// Millimeters per inch (exact international definition).
const MM_PER_INCH: f64 = 25.4;

/// Maximum physically plausible 1-hour precipitation rate accepted from MRMS (mm/hr).
/// World 1-hour rainfall record is ~305 mm; 500 mm/hr catches corrupt/sentinel overflows.
const MAX_HOURLY_MM: f64 = 500.0;

/// Maximum decompressed GRIB2 payload accepted (16 MiB). Real MRMS 01H Pass2 files are ~0.5 MiB.
const MAX_GRIB_BYTES: u64 = 16 * 1024 * 1024;

/// Maximum PNG scanline width/height accepted to bound allocation on untrusted input.
const MAX_GRID_DIM: u32 = 16_384;

/// Supported NOAA MRMS S3 domains covering all 50 US states.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MrmsDomain {
    Conus,
    Alaska,
    Hawaii,
}

impl MrmsDomain {
    pub const ALL: [Self; 3] = [Self::Conus, Self::Alaska, Self::Hawaii];

    /// S3 top-level prefix on `noaa-mrms-pds.s3.amazonaws.com`.
    pub const fn s3_prefix(self) -> &'static str {
        match self {
            Self::Conus => "CONUS",
            Self::Alaska => "ALASKA",
            Self::Hawaii => "HAWAII",
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Conus => "conus",
            Self::Alaska => "alaska",
            Self::Hawaii => "hawaii",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "conus" => Some(Self::Conus),
            "alaska" => Some(Self::Alaska),
            "hawaii" => Some(Self::Hawaii),
            _ => None,
        }
    }

    /// Select the MRMS domain for a US station's latitude and longitude (degrees East, `-180..=180`).
    pub fn for_coords(lat: f64, lon: f64) -> Option<Self> {
        if !lat.is_finite() || !lon.is_finite() {
            return None;
        }
        let lon360 = if lon < 0.0 { lon + 360.0 } else { lon };
        // CONUS: lat 20.005..=54.995, lon 230.005..=299.995 (-129.995..-60.005)
        if (20.0..=55.0).contains(&lat) && (230.0..=300.0).contains(&lon360) {
            return Some(Self::Conus);
        }
        // ALASKA: lat 50.005..=71.995, lon 184.005..=233.995 (-175.995..-126.005)
        if (50.0..=72.0).contains(&lat) && (184.0..=234.0).contains(&lon360) {
            return Some(Self::Alaska);
        }
        // HAWAII: lat 15.003..=25.998, lon 196.002..=208.997 (-163.998..-151.003)
        if (15.0..=26.0).contains(&lat) && (196.0..=209.0).contains(&lon360) {
            return Some(Self::Hawaii);
        }
        None
    }

    /// Public HTTPS URL on the NOAA AWS Open Data bucket for one UTC hour ending at `hour_end`.
    pub fn pass2_hourly_url(self, hour_end: OffsetDateTime) -> String {
        let utc = hour_end.to_offset(time::UtcOffset::UTC);
        let date = format!(
            "{:04}{:02}{:02}",
            utc.year(),
            u8::from(utc.month()),
            utc.day()
        );
        let hh = format!("{:02}", utc.hour());
        format!(
            "https://noaa-mrms-pds.s3.amazonaws.com/{}/MultiSensor_QPE_01H_Pass2_00.00/{}/MRMS_MultiSensor_QPE_01H_Pass2_00.00_{}-{}0000.grib2.gz",
            self.s3_prefix(),
            date,
            date,
            hh
        )
    }
}

/// Station coordinate input for MRMS grid lookup.
#[derive(Clone, Debug, PartialEq)]
pub struct StationCoord {
    pub station_id: String,
    pub latitude: f64,
    pub longitude: f64,
}

/// Decoded precipitation reading for one station from one MRMS hourly grid.
#[derive(Clone, Debug, PartialEq)]
pub struct MrmsStationValue {
    pub station_id: String,
    pub grid_row: u32,
    pub grid_col: u32,
    /// Measured 1-hour liquid-equivalent precipitation in inches (`None` for `< 0.0` missing sentinel).
    pub liquid_in: Option<f64>,
    /// Validation status: `"validated"`, `"missing"`, or `"rejected"`.
    pub status: &'static str,
    pub reason: Option<String>,
}

/// Parsed metadata and extracted station values for one MRMS hourly GRIB2 message.
#[derive(Clone, Debug, PartialEq)]
pub struct MrmsHourGrid {
    /// Reference time encoded in GRIB2 Section 1 (valid end of the 1-hour accumulation).
    pub valid_end: OffsetDateTime,
    pub ni: u32,
    pub nj: u32,
    pub stations: Vec<MrmsStationValue>,
}

#[derive(Clone, Copy, Debug)]
struct GridDef {
    ni: u32,
    nj: u32,
    la1_deg: f64,
    lo1_deg: f64,
    la2_deg: f64,
    lo2_deg: f64,
    di_deg: f64,
    dj_deg: f64,
    scanning_mode: u8,
}

impl GridDef {
    /// Map `(lat, lon)` to nearest `(row, col)` if inside the grid's bounding box (within half a cell).
    fn locate(&self, lat: f64, lon: f64) -> Option<(u32, u32)> {
        if !lat.is_finite() || !lon.is_finite() || self.di_deg <= 0.0 || self.dj_deg <= 0.0 {
            return None;
        }
        let lon360 = if lon < 0.0 { lon + 360.0 } else { lon };
        let (lat_min, lat_max) = if self.la1_deg <= self.la2_deg {
            (self.la1_deg, self.la2_deg)
        } else {
            (self.la2_deg, self.la1_deg)
        };
        let (lon_min, lon_max) = if self.lo1_deg <= self.lo2_deg {
            (self.lo1_deg, self.lo2_deg)
        } else {
            (self.lo2_deg, self.lo1_deg)
        };
        if lat < lat_min - self.dj_deg * 0.5
            || lat > lat_max + self.dj_deg * 0.5
            || lon360 < lon_min - self.di_deg * 0.5
            || lon360 > lon_max + self.di_deg * 0.5
        {
            return None;
        }
        // Scanning mode bit 0 (0x80): 0 = +i (west->east), 1 = -i (east->west).
        // Scanning mode bit 1 (0x40): 0 = -j (north->south), 1 = +j (south->north).
        let col_f = if (self.scanning_mode & 0x80) == 0 {
            (lon360 - self.lo1_deg) / self.di_deg
        } else {
            (self.lo1_deg - lon360) / self.di_deg
        };
        let row_f = if (self.scanning_mode & 0x40) == 0 {
            (self.la1_deg - lat) / self.dj_deg
        } else {
            (lat - self.la1_deg) / self.dj_deg
        };
        let col = col_f.round() as i64;
        let row = row_f.round() as i64;
        if col < 0 || row < 0 || col >= i64::from(self.ni) || row >= i64::from(self.nj) {
            return None;
        }
        Some((row as u32, col as u32))
    }
}

#[derive(Clone, Copy, Debug)]
struct DataRepr {
    npts: u32,
    ref_val: f32,
    binary_scale: i16,
    decimal_scale: i16,
    bits_per_value: u8,
}

impl DataRepr {
    fn decode_raw(&self, raw: u32) -> f64 {
        let two_e = 2.0_f64.powi(i32::from(self.binary_scale));
        let ten_d = 10.0_f64.powi(i32::from(self.decimal_scale));
        (f64::from(self.ref_val) + f64::from(raw) * two_e) / ten_d
    }
}

/// Decompress a `.grib2.gz` MRMS hourly file and extract precipitation values for `stations`.
pub fn extract_stations_gz(grib2_gz: &[u8], stations: &[StationCoord]) -> Result<MrmsHourGrid> {
    let mut raw = Vec::new();
    GzDecoder::new(grib2_gz)
        .take(MAX_GRIB_BYTES + 1)
        .read_to_end(&mut raw)
        .map_err(|e| anyhow!("failed to gunzip MRMS GRIB2: {e}"))?;
    ensure!(
        raw.len() as u64 <= MAX_GRIB_BYTES,
        "decompressed MRMS GRIB2 exceeds {} MiB cap",
        MAX_GRIB_BYTES / (1024 * 1024)
    );
    extract_stations(&raw, stations)
}

/// Parse an uncompressed MRMS GRIB2 message and extract precipitation values for `stations`.
fn extract_stations(grib2: &[u8], stations: &[StationCoord]) -> Result<MrmsHourGrid> {
    ensure!(
        grib2.len() >= 20 && &grib2[0..4] == b"GRIB",
        "missing GRIB2 indicator magic"
    );
    ensure!(grib2[7] == 2, "unsupported GRIB edition {}", grib2[7]);
    let total_len = u64::from_be_bytes(grib2[8..16].try_into()?);
    ensure!(
        total_len as usize <= grib2.len() && total_len >= 20,
        "truncated GRIB2 message: declared {total_len}, actual {}",
        grib2.len()
    );
    let msg = &grib2[..total_len as usize];
    ensure!(
        &msg[msg.len() - 4..] == b"7777",
        "missing GRIB2 end section 7777"
    );

    let mut pos = 16usize;
    let mut valid_end: Option<OffsetDateTime> = None;
    let mut grid: Option<GridDef> = None;
    let mut repr: Option<DataRepr> = None;
    let mut bitmap_indicator: Option<u8> = None;
    let mut section7_payload: Option<&[u8]> = None;

    while pos + 4 <= msg.len() {
        if &msg[pos..pos + 4] == b"7777" {
            break;
        }
        ensure!(pos + 5 <= msg.len(), "truncated GRIB2 section header");
        let sec_len = u32::from_be_bytes(msg[pos..pos + 4].try_into()?) as usize;
        ensure!(
            sec_len >= 5 && pos + sec_len <= msg.len(),
            "invalid GRIB2 section length {sec_len} at offset {pos}"
        );
        let sec_num = msg[pos + 4];
        let sec = &msg[pos..pos + sec_len];
        match sec_num {
            1 => valid_end = Some(parse_section1(sec)?),
            3 => grid = Some(parse_section3(sec)?),
            5 => repr = Some(parse_section5(sec)?),
            6 => {
                ensure!(sec.len() >= 6, "truncated GRIB2 Section 6");
                bitmap_indicator = Some(sec[5]);
            }
            7 => section7_payload = Some(&sec[5..]),
            2 | 4 => {}
            other => bail!("unexpected GRIB2 section number {other}"),
        }
        pos += sec_len;
    }

    let valid_end = valid_end.ok_or_else(|| anyhow!("GRIB2 missing Section 1"))?;
    let grid = grid.ok_or_else(|| anyhow!("GRIB2 missing Section 3"))?;
    let repr = repr.ok_or_else(|| anyhow!("GRIB2 missing Section 5"))?;
    let bmap = bitmap_indicator.ok_or_else(|| anyhow!("GRIB2 missing Section 6"))?;
    ensure!(
        bmap == 255,
        "unsupported GRIB2 Section 6 bitmap indicator {bmap} (expected 255 = no bitmap)"
    );
    let payload = section7_payload.ok_or_else(|| anyhow!("GRIB2 missing Section 7"))?;

    let expected_pts = u64::from(grid.ni) * u64::from(grid.nj);
    ensure!(
        expected_pts == u64::from(repr.npts),
        "GRIB2 grid point count mismatch: {}x{} != {}",
        grid.ni,
        grid.nj,
        repr.npts
    );

    // Group requested stations by target grid row for streaming single-pass extraction.
    let mut by_row: BTreeMap<u32, Vec<(usize, u32)>> = BTreeMap::new();
    let mut located: Vec<Option<(u32, u32)>> = Vec::with_capacity(stations.len());
    for (idx, station) in stations.iter().enumerate() {
        let pos = grid.locate(station.latitude, station.longitude);
        if let Some((row, col)) = pos {
            by_row.entry(row).or_default().push((idx, col));
        }
        located.push(pos);
    }

    let mut raw_values: Vec<Option<u32>> = vec![None; stations.len()];
    if !by_row.is_empty() {
        if repr.bits_per_value == 0 {
            // Constant field: every cell equals reference value (raw = 0).
            for (idx, pos) in located.iter().enumerate() {
                if pos.is_some() {
                    raw_values[idx] = Some(0);
                }
            }
        } else {
            decode_png_cells(
                payload,
                grid.ni,
                grid.nj,
                repr.bits_per_value,
                &by_row,
                &mut raw_values,
            )?;
        }
    }

    let mut results = Vec::new();
    for (idx, station) in stations.iter().enumerate() {
        let Some((grid_row, grid_col)) = located[idx] else {
            continue;
        };
        let raw = raw_values[idx].ok_or_else(|| {
            anyhow!(
                "internal error: missing decoded cell for {}",
                station.station_id
            )
        })?;
        let mm = repr.decode_raw(raw);
        let (liquid_in, status, reason) = classify_mm(mm);
        results.push(MrmsStationValue {
            station_id: station.station_id.clone(),
            grid_row,
            grid_col,
            liquid_in,
            status,
            reason,
        });
    }

    Ok(MrmsHourGrid {
        valid_end,
        ni: grid.ni,
        nj: grid.nj,
        stations: results,
    })
}

fn classify_mm(mm: f64) -> (Option<f64>, &'static str, Option<String>) {
    if !mm.is_finite() {
        return (None, "rejected", Some("non-finite MRMS value".into()));
    }
    if mm < 0.0 {
        // MRMS encodes missing / no-radar-coverage pixels as -1.0 or -3.0 mm.
        // Missing observations stay missing; never coerce them to zero.
        return (
            None,
            "missing",
            Some(format!("MRMS missing sentinel ({mm:.1} mm)")),
        );
    }
    if mm > MAX_HOURLY_MM {
        return (
            None,
            "rejected",
            Some(format!("MRMS hourly value {mm:.1} mm exceeds bound")),
        );
    }
    (Some(mm / MM_PER_INCH), "validated", None)
}

fn parse_section1(sec: &[u8]) -> Result<OffsetDateTime> {
    ensure!(sec.len() >= 19, "truncated GRIB2 Section 1");
    let year = i32::from(u16::from_be_bytes(sec[12..14].try_into()?));
    let month = Month::try_from(sec[14]).map_err(|_| anyhow!("invalid GRIB2 month {}", sec[14]))?;
    let day = sec[15];
    let hour = sec[16];
    let minute = sec[17];
    let second = sec[18];
    let date = Date::from_calendar_date(year, month, day)
        .map_err(|e| anyhow!("invalid GRIB2 date: {e}"))?;
    let time =
        Time::from_hms(hour, minute, second).map_err(|e| anyhow!("invalid GRIB2 time: {e}"))?;
    Ok(PrimitiveDateTime::new(date, time).assume_utc())
}

fn parse_grib_i32(bytes: [u8; 4]) -> i32 {
    let raw = u32::from_be_bytes(bytes);
    if (raw & 0x8000_0000) != 0 {
        -((raw & 0x7FFF_FFFF) as i32)
    } else {
        raw as i32
    }
}

fn parse_grib_i16(bytes: [u8; 2]) -> i16 {
    let raw = u16::from_be_bytes(bytes);
    if (raw & 0x8000) != 0 {
        -((raw & 0x7FFF) as i16)
    } else {
        raw as i16
    }
}

fn parse_section3(sec: &[u8]) -> Result<GridDef> {
    ensure!(sec.len() >= 72, "truncated GRIB2 Section 3");
    let template = u16::from_be_bytes(sec[12..14].try_into()?);
    ensure!(
        template == 0,
        "unsupported GRIB2 Grid Definition Template 3.{template} (expected 3.0 lat/lon)"
    );
    let ni = u32::from_be_bytes(sec[30..34].try_into()?);
    let nj = u32::from_be_bytes(sec[34..38].try_into()?);
    ensure!(
        ni > 0 && nj > 0 && ni <= MAX_GRID_DIM && nj <= MAX_GRID_DIM,
        "invalid MRMS grid dimensions {ni}x{nj}"
    );
    let la1_deg = f64::from(parse_grib_i32(sec[46..50].try_into()?)) / 1_000_000.0;
    let lo1_deg = f64::from(parse_grib_i32(sec[50..54].try_into()?)) / 1_000_000.0;
    let la2_deg = f64::from(parse_grib_i32(sec[55..59].try_into()?)) / 1_000_000.0;
    let lo2_deg = f64::from(parse_grib_i32(sec[59..63].try_into()?)) / 1_000_000.0;
    let di_deg = f64::from(u32::from_be_bytes(sec[63..67].try_into()?)) / 1_000_000.0;
    let dj_deg = f64::from(u32::from_be_bytes(sec[67..71].try_into()?)) / 1_000_000.0;
    let scanning_mode = sec[71];
    ensure!(
        (scanning_mode & 0x3F) == 0,
        "unsupported GRIB2 scanning mode 0x{scanning_mode:02x}"
    );
    Ok(GridDef {
        ni,
        nj,
        la1_deg,
        lo1_deg,
        la2_deg,
        lo2_deg,
        di_deg,
        dj_deg,
        scanning_mode,
    })
}

fn parse_section5(sec: &[u8]) -> Result<DataRepr> {
    ensure!(sec.len() >= 20, "truncated GRIB2 Section 5");
    let npts = u32::from_be_bytes(sec[5..9].try_into()?);
    let template = u16::from_be_bytes(sec[9..11].try_into()?);
    ensure!(
        template == 41,
        "unsupported GRIB2 Data Representation Template 5.{template} (expected 5.41 PNG)"
    );
    let ref_val = f32::from_be_bytes(sec[11..15].try_into()?);
    let binary_scale = parse_grib_i16(sec[15..17].try_into()?);
    let decimal_scale = parse_grib_i16(sec[17..19].try_into()?);
    let bits_per_value = sec[19];
    ensure!(
        matches!(bits_per_value, 0 | 8 | 16 | 24 | 32),
        "unsupported GRIB2 PNG bits_per_value {bits_per_value}"
    );
    Ok(DataRepr {
        npts,
        ref_val,
        binary_scale,
        decimal_scale,
        bits_per_value,
    })
}

/// Stream-decode a PNG payload (GRIB2 Template 5.41) row-by-row, unfiltering scanlines
/// and extracting only the requested `(row, col)` cells.
fn decode_png_cells(
    png: &[u8],
    expected_w: u32,
    expected_h: u32,
    bits_per_value: u8,
    by_row: &BTreeMap<u32, Vec<(usize, u32)>>,
    out: &mut [Option<u32>],
) -> Result<()> {
    const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    ensure!(
        png.len() >= 8 && &png[..8] == PNG_MAGIC,
        "invalid PNG signature in GRIB2 Section 7"
    );

    let mut pos = 8usize;
    let mut ihdr: Option<(u32, u32, u8, u8)> = None;
    let mut idat = Vec::new();
    let mut saw_iend = false;

    while pos + 12 <= png.len() {
        let len = u32::from_be_bytes(png[pos..pos + 4].try_into()?) as usize;
        let ctype = &png[pos + 4..pos + 8];
        let data_start = pos + 8;
        let data_end = data_start
            .checked_add(len)
            .ok_or_else(|| anyhow!("PNG chunk length overflow"))?;
        ensure!(data_end + 4 <= png.len(), "truncated PNG chunk");
        let data = &png[data_start..data_end];
        match ctype {
            b"IHDR" => {
                ensure!(data.len() == 13, "invalid PNG IHDR length");
                let w = u32::from_be_bytes(data[0..4].try_into()?);
                let h = u32::from_be_bytes(data[4..8].try_into()?);
                let depth = data[8];
                let color = data[9];
                let compression = data[10];
                let filter = data[11];
                let interlace = data[12];
                ensure!(
                    compression == 0 && filter == 0 && interlace == 0,
                    "unsupported PNG IHDR flags ({compression}, {filter}, {interlace})"
                );
                ihdr = Some((w, h, depth, color));
            }
            b"IDAT" => idat.extend_from_slice(data),
            b"IEND" => {
                saw_iend = true;
                break;
            }
            _ => {}
        }
        pos = data_end + 4;
    }

    ensure!(saw_iend, "PNG missing IEND chunk");
    let (w, h, depth, color) = ihdr.ok_or_else(|| anyhow!("PNG missing IHDR chunk"))?;
    ensure!(
        w == expected_w && h == expected_h,
        "PNG dimensions {w}x{h} differ from GRIB2 grid {expected_w}x{expected_h}"
    );
    let bpp: usize = match (bits_per_value, depth, color) {
        (8, 8, 0) => 1,
        (16, 16, 0) => 2,
        (24, 8, 2) => 3,
        (32, 8, 6) => 4,
        _ => bail!(
            "unsupported GRIB2 PNG pixel format: bits={bits_per_value}, depth={depth}, color={color}"
        ),
    };

    let row_bytes = (w as usize)
        .checked_mul(bpp)
        .ok_or_else(|| anyhow!("PNG row byte overflow"))?;
    let max_needed_row = by_row.keys().next_back().copied().unwrap_or(0);

    let mut decoder = ZlibDecoder::new(idat.as_slice());
    let mut prev = vec![0u8; row_bytes];
    let mut curr = vec![0u8; row_bytes];
    let mut filter_byte = [0u8; 1];

    for row in 0..=max_needed_row {
        decoder
            .read_exact(&mut filter_byte)
            .map_err(|e| anyhow!("truncated PNG scanline filter at row {row}: {e}"))?;
        decoder
            .read_exact(&mut curr)
            .map_err(|e| anyhow!("truncated PNG scanline data at row {row}: {e}"))?;
        unfilter_scanline(filter_byte[0], &mut curr, &prev, bpp)?;

        if let Some(targets) = by_row.get(&row) {
            for &(station_idx, col) in targets {
                let offset = (col as usize) * bpp;
                let value = match bpp {
                    1 => u32::from(curr[offset]),
                    2 => u32::from(u16::from_be_bytes([curr[offset], curr[offset + 1]])),
                    3 => {
                        (u32::from(curr[offset]) << 16)
                            | (u32::from(curr[offset + 1]) << 8)
                            | u32::from(curr[offset + 2])
                    }
                    4 => u32::from_be_bytes([
                        curr[offset],
                        curr[offset + 1],
                        curr[offset + 2],
                        curr[offset + 3],
                    ]),
                    _ => unreachable!(),
                };
                out[station_idx] = Some(value);
            }
        }
        std::mem::swap(&mut prev, &mut curr);
    }

    Ok(())
}

fn unfilter_scanline(filter: u8, curr: &mut [u8], prev: &[u8], bpp: usize) -> Result<()> {
    match filter {
        0 => Ok(()),
        1 => {
            for i in bpp..curr.len() {
                curr[i] = curr[i].wrapping_add(curr[i - bpp]);
            }
            Ok(())
        }
        2 => {
            for i in 0..curr.len() {
                curr[i] = curr[i].wrapping_add(prev[i]);
            }
            Ok(())
        }
        3 => {
            for i in 0..curr.len() {
                let left = if i >= bpp {
                    u16::from(curr[i - bpp])
                } else {
                    0
                };
                let up = u16::from(prev[i]);
                curr[i] = curr[i].wrapping_add(((left + up) / 2) as u8);
            }
            Ok(())
        }
        4 => {
            for i in 0..curr.len() {
                let a = if i >= bpp { curr[i - bpp] } else { 0 };
                let b = prev[i];
                let c = if i >= bpp { prev[i - bpp] } else { 0 };
                curr[i] = curr[i].wrapping_add(paeth(a, b, c));
            }
            Ok(())
        }
        other => bail!("invalid PNG scanline filter type {other}"),
    }
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let a_i = i32::from(a);
    let b_i = i32::from(b);
    let c_i = i32::from(c);
    let p = a_i + b_i - c_i;
    let pa = (p - a_i).abs();
    let pb = (p - b_i).abs();
    let pc = (p - c_i).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{
        Compression,
        write::{GzEncoder, ZlibEncoder},
    };
    use std::io::Write;
    use time::macros::datetime;

    fn png_chunk(ctype: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + data.len());
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(ctype);
        out.extend_from_slice(data);
        out.extend_from_slice(&0u32.to_be_bytes()); // CRC not checked by reader
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn build_mrms_grib2(
        valid_end: OffsetDateTime,
        ni: u32,
        nj: u32,
        la1: f64,
        lo1: f64,
        step: f64,
        ref_val: f32,
        decimal_scale: i16,
        bits: u8,
        rows: &[Vec<u32>],
        filters: &[u8],
    ) -> Vec<u8> {
        // Section 1
        let mut s1 = vec![0u8; 21];
        s1[0..4].copy_from_slice(&(21u32).to_be_bytes());
        s1[4] = 1;
        s1[12..14].copy_from_slice(&(valid_end.year() as u16).to_be_bytes());
        s1[14] = u8::from(valid_end.month());
        s1[15] = valid_end.day();
        s1[16] = valid_end.hour();
        s1[17] = valid_end.minute();
        s1[18] = valid_end.second();

        // Section 3 (Template 3.0)
        let mut s3 = vec![0u8; 72];
        s3[0..4].copy_from_slice(&(72u32).to_be_bytes());
        s3[4] = 3;
        s3[30..34].copy_from_slice(&ni.to_be_bytes());
        s3[34..38].copy_from_slice(&nj.to_be_bytes());
        let la2 = la1 - step * f64::from(nj - 1);
        let lo2 = lo1 + step * f64::from(ni - 1);
        s3[46..50].copy_from_slice(&((la1 * 1e6).round() as i32).to_be_bytes());
        s3[50..54].copy_from_slice(&((lo1 * 1e6).round() as i32).to_be_bytes());
        s3[55..59].copy_from_slice(&((la2 * 1e6).round() as i32).to_be_bytes());
        s3[59..63].copy_from_slice(&((lo2 * 1e6).round() as i32).to_be_bytes());
        s3[63..67].copy_from_slice(&((step * 1e6).round() as u32).to_be_bytes());
        s3[67..71].copy_from_slice(&((step * 1e6).round() as u32).to_be_bytes());
        s3[71] = 0x00;

        // Section 5 (Template 5.41)
        let mut s5 = vec![0u8; 21];
        s5[0..4].copy_from_slice(&(21u32).to_be_bytes());
        s5[4] = 5;
        s5[5..9].copy_from_slice(&(ni * nj).to_be_bytes());
        s5[9..11].copy_from_slice(&41u16.to_be_bytes());
        s5[11..15].copy_from_slice(&ref_val.to_be_bytes());
        s5[15..17].copy_from_slice(&0u16.to_be_bytes());
        let d_enc: u16 = if decimal_scale < 0 {
            0x8000 | ((-decimal_scale) as u16)
        } else {
            decimal_scale as u16
        };
        s5[17..19].copy_from_slice(&d_enc.to_be_bytes());
        s5[19] = bits;

        // Section 6
        let s6 = vec![0, 0, 0, 6, 6, 255];

        // Section 7 (PNG payload)
        let png_payload = if bits == 0 {
            vec![]
        } else {
            let bpp = (bits / 8) as usize;
            let mut raw_img = Vec::new();
            let mut prev = vec![0u8; (ni as usize) * bpp];
            for (r, row_vals) in rows.iter().enumerate() {
                let f = filters[r % filters.len()];
                raw_img.push(f);
                let mut plain = Vec::with_capacity((ni as usize) * bpp);
                for &v in row_vals {
                    match bpp {
                        1 => plain.push(v as u8),
                        2 => plain.extend_from_slice(&(v as u16).to_be_bytes()),
                        _ => unreachable!(),
                    }
                }
                for i in 0..plain.len() {
                    let a = if i >= bpp { plain[i - bpp] } else { 0 };
                    let b = prev[i];
                    let c = if i >= bpp { prev[i - bpp] } else { 0 };
                    let enc = match f {
                        0 => plain[i],
                        1 => plain[i].wrapping_sub(a),
                        2 => plain[i].wrapping_sub(b),
                        3 => plain[i].wrapping_sub(((u16::from(a) + u16::from(b)) / 2) as u8),
                        4 => plain[i].wrapping_sub(paeth(a, b, c)),
                        _ => unreachable!(),
                    };
                    raw_img.push(enc);
                }
                prev = plain;
            }
            let mut z = ZlibEncoder::new(Vec::new(), Compression::default());
            z.write_all(&raw_img).unwrap();
            let compressed = z.finish().unwrap();

            let mut ihdr = Vec::with_capacity(13);
            ihdr.extend_from_slice(&ni.to_be_bytes());
            ihdr.extend_from_slice(&nj.to_be_bytes());
            ihdr.push(bits);
            ihdr.push(0); // grayscale
            ihdr.extend_from_slice(&[0, 0, 0]);

            let mut png = Vec::new();
            png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
            png.extend_from_slice(&png_chunk(b"IHDR", &ihdr));
            png.extend_from_slice(&png_chunk(b"IDAT", &compressed));
            png.extend_from_slice(&png_chunk(b"IEND", &[]));
            png
        };

        let mut s7 = Vec::with_capacity(5 + png_payload.len());
        s7.extend_from_slice(&((5 + png_payload.len()) as u32).to_be_bytes());
        s7.push(7);
        s7.extend_from_slice(&png_payload);

        let total_len = 16 + s1.len() + s3.len() + s5.len() + s6.len() + s7.len() + 4;
        let mut msg = Vec::with_capacity(total_len);
        msg.extend_from_slice(b"GRIB");
        msg.extend_from_slice(&[0, 0, 209, 2]);
        msg.extend_from_slice(&(total_len as u64).to_be_bytes());
        msg.extend_from_slice(&s1);
        msg.extend_from_slice(&s3);
        msg.extend_from_slice(&s5);
        msg.extend_from_slice(&s6);
        msg.extend_from_slice(&s7);
        msg.extend_from_slice(b"7777");
        msg
    }

    #[test]
    fn decodes_16bit_png_mrms_grid_with_all_filters_and_sentinels() {
        // R = -30.0, D = 1 => mm = (-30 + raw) / 10.0
        // raw=0 -> -3.0 mm (missing sentinel)
        // raw=30 -> 0.0 mm (0.0 in)
        // raw=284 -> 25.4 mm (1.0 in)
        // raw=55 -> 2.5 mm (~0.0984 in)
        let rows = vec![
            vec![0, 30, 55, 284],
            vec![30, 284, 0, 55],
            vec![55, 0, 284, 30],
            vec![284, 55, 30, 0],
            vec![30, 30, 55, 284],
        ];
        let grib = build_mrms_grib2(
            datetime!(2026-12-17 15:00 UTC),
            4,
            5,
            45.0,
            265.0, // -95.0 E
            0.01,
            -30.0,
            1,
            16,
            &rows,
            &[0, 1, 2, 3, 4],
        );
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&grib).unwrap();
        let gz_bytes = gz.finish().unwrap();

        let stations = vec![
            StationCoord {
                station_id: "KMISS".into(),
                latitude: 45.00,
                longitude: -95.00,
            }, // (0,0) -> -3.0 mm
            StationCoord {
                station_id: "KZERO".into(),
                latitude: 45.00,
                longitude: -94.99,
            }, // (0,1) -> 0.0 mm
            StationCoord {
                station_id: "KONE".into(),
                latitude: 44.99,
                longitude: -94.99,
            }, // (1,1) -> 25.4 mm = 1.0 in
            StationCoord {
                station_id: "KPAETH".into(),
                latitude: 44.96,
                longitude: -94.97,
            }, // (4,3) -> 25.4 mm = 1.0 in
            StationCoord {
                station_id: "KOUT".into(),
                latitude: 10.0,
                longitude: -10.0,
            }, // outside grid
        ];

        let grid = extract_stations_gz(&gz_bytes, &stations).unwrap();
        assert_eq!(grid.valid_end, datetime!(2026-12-17 15:00 UTC));
        assert_eq!(grid.stations.len(), 4);

        assert_eq!(grid.stations[0].station_id, "KMISS");
        assert_eq!(grid.stations[0].liquid_in, None);
        assert_eq!(grid.stations[0].status, "missing");

        assert_eq!(grid.stations[1].station_id, "KZERO");
        assert_eq!(grid.stations[1].liquid_in, Some(0.0));
        assert_eq!(grid.stations[1].status, "validated");

        assert_eq!(grid.stations[2].station_id, "KONE");
        assert!((grid.stations[2].liquid_in.unwrap() - 1.0).abs() < 1e-9);

        assert_eq!(grid.stations[3].station_id, "KPAETH");
        assert!((grid.stations[3].liquid_in.unwrap() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn decodes_constant_zero_bit_field() {
        let grib = build_mrms_grib2(
            datetime!(2026-12-17 16:00 UTC),
            2,
            2,
            25.0,
            200.0,
            0.005,
            0.0,
            1,
            0,
            &[],
            &[],
        );
        let grid = extract_stations(
            &grib,
            &[StationCoord {
                station_id: "PHNL".into(),
                latitude: 25.0,
                longitude: -160.0,
            }],
        )
        .unwrap();
        assert_eq!(grid.stations.len(), 1);
        assert_eq!(grid.stations[0].liquid_in, Some(0.0));
        assert_eq!(grid.stations[0].status, "validated");
    }

    #[test]
    fn selects_domain_for_conus_alaska_and_hawaii() {
        assert_eq!(
            MrmsDomain::for_coords(41.97, -87.90),
            Some(MrmsDomain::Conus)
        ); // KORD
        assert_eq!(
            MrmsDomain::for_coords(61.17, -149.99),
            Some(MrmsDomain::Alaska)
        ); // PANC
        assert_eq!(
            MrmsDomain::for_coords(21.32, -157.92),
            Some(MrmsDomain::Hawaii)
        ); // PHNL
        assert_eq!(MrmsDomain::for_coords(51.47, -0.45), None); // EGLL
    }
}
