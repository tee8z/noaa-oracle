"""Read selected *whole fields* from NOAA's public GRIB2 objects using wgrib2 indexes."""
from dataclasses import dataclass
from datetime import timedelta
import hashlib
import re
from urllib.request import Request, urlopen

import eccodes as ec
import numpy as np

GFS = "https://noaa-gfs-bdp-pds.s3.amazonaws.com/gfs.{0:%Y%m%d}/{0:%H}/atmos/gfs.t{0:%H}z.pgrb2.1p00.f{1:03d}"
HRRR = "https://noaa-hrrr-bdp-pds.s3.amazonaws.com/hrrr.{0:%Y%m%d}/conus/hrrr.t{0:%H}z.wrfsfcf{1:02d}.grib2"
REPORTS = "https://www.spc.noaa.gov/climo/reports/{:%y%m%d}_rpts_wind.csv"
MIB = 1024 ** 2


def download(url, limit, span=None):
    headers = {"User-Agent": "noaa-oracle-bulk/1 (https://github.com/tee8z/noaa-oracle)"}
    if span is not None:
        start, stop = span
        if not 0 < stop - start <= limit:
            raise ValueError("invalid byte count")
        headers["Range"] = f"bytes={start}-{stop - 1}"
    with urlopen(Request(url, headers=headers), timeout=45) as response:
        if span is not None:
            header = response.headers.get("Content-Range", "")
            if response.status != 206 or not re.fullmatch(f"bytes {start}-{stop - 1}/[0-9]+", header):
                raise ValueError("server did not honor the field range")
            limit = stop - start
        data = response.read(limit + 1)
        if len(data) > limit or (span is not None and len(data) != limit):
            raise ValueError("oversized or truncated NOAA input")
        return data


def inventory(data, cycle, wanted):
    records = [line.split(":") for line in data.decode("ascii").splitlines()]
    spans = {}
    for record, following in zip(records, records[1:]):
        if len(record) < 6 or record[2] != f"d={cycle:%Y%m%d%H}":
            raise ValueError("wrong cycle or invalid inventory")
        key = record[3], record[4]
        if key in wanted:
            start, stop = int(record[1]), int(following[1])
            if key in spans or not 0 <= start < stop:
                raise ValueError(f"ambiguous GRIB record {key}")
            spans[key] = start, stop
    if spans.keys() != wanted:
        raise ValueError(f"missing GRIB fields {wanted - spans.keys()}")
    return spans


@dataclass
class Grid:
    lat: np.ndarray
    lon: np.ndarray
    fingerprint: str


def decode(blob, cycle, lead, grid, key):
    if (blob[:4] != b"GRIB" or blob[7:8] != b"\x02" or blob[-4:] != b"7777"
            or int.from_bytes(blob[8:16], "big") != len(blob)):
        raise ValueError("truncated or compound GRIB message")
    handle = ec.codes_new_from_message(blob)
    try:
        def get(name):
            return ec.codes_get(handle, name)
        valid = cycle + timedelta(hours=lead)
        if (get("dataDate"), get("dataTime"), get("validityDate"), get("validityTime")) != (
                int(cycle.strftime("%Y%m%d")), cycle.hour * 100,
                int(valid.strftime("%Y%m%d")), valid.hour * 100):
            raise ValueError("incorrect GRIB cycle or valid hour")
        if get("centre") != "kwbc" or not 0 < get("numberOfPoints") <= 2_000_000:
            raise ValueError("unexpected GRIB center or grid size")
        name, layer = key
        parameter = {"SPFH": (1, 0), "UGRD": (2, 2), "VGRD": (2, 3), "PRMSL": (3, 1),
                     "PRES": (3, 0), "MXUPHL": (7, 199), "MNUPHL": (7, 200),
                     "REFC": (16, 196), "GUST": (2, 22)}
        if (get("discipline") != 0 or
                (get("parameterCategory"), get("parameterNumber")) != parameter[name]):
            raise ValueError(f"wrong GRIB parameter for {name}")
        if layer.endswith(" mb") and (get("typeOfLevel") != "isobaricInhPa" or
                                     get("level") != int(layer.split()[0])):
            raise ValueError("incorrect pressure level")
        if name in ("MXUPHL", "MNUPHL"):
            if (get("startStep"), get("endStep")) != (lead - 1, lead):
                raise ValueError("incorrect helicity interval")
        fingerprint = get("md5Section3")
        shape = get("Ny"), get("Nx")
        if grid is None:
            lat = ec.codes_get_array(handle, "latitudes").reshape(shape)
            lon = ec.codes_get_array(handle, "longitudes").reshape(shape)
            grid = Grid(lat, (lon + 180) % 360 - 180, fingerprint)
        if grid.fingerprint != fingerprint:
            raise ValueError("inconsistent grids")
        values = ec.codes_get_values(handle).reshape(shape)
        if get("numberOfMissing"):
            values[values == get("missingValue")] = np.nan
        return grid, values
    finally:
        ec.codes_release(handle)


def fields(template, cycle, lead, groups, grid=None, fetch=download):
    url = template.format(cycle, lead)
    idx = fetch(url + ".idx", MIB)
    spans = inventory(idx, cycle, set().union(*groups))
    receipt = {"url": url, "index_sha256": hashlib.sha256(idx).hexdigest(), "ranges": []}
    values = {}
    for group in groups:
        first = min(spans[k][0] for k in group)
        stop = max(spans[k][1] for k in group)
        blob = fetch(url, 24 * MIB, (first, stop))
        receipt["ranges"].append([first, stop, hashlib.sha256(blob).hexdigest()])
        for key in sorted(group):
            a, b = spans[key]
            grid, values[key] = decode(blob[a-first:b-first], cycle, lead, grid, key)
    return grid, values, receipt


PRESSURES = (*range(300, 901, 50), 925, 950, 975, 1000)
MSLP = ("PRMSL", "mean sea level")
SURFACE = ("PRES", "surface")
GFS_GROUPS = [{MSLP}, {SURFACE} | {(name, f"{p} mb") for p in PRESSURES
                                  for name in ("SPFH", "UGRD", "VGRD")}]
REFLECTIVITY = ("REFC", "entire atmosphere")
GUST = ("GUST", "surface")
UH_MAX = ("MXUPHL", "5000-2000 m above ground")
UH_MIN = ("MNUPHL", "5000-2000 m above ground")
HRRR_GROUPS = [{REFLECTIVITY}, {GUST}, {UH_MAX, UH_MIN}]


def vapor_transport(surface_pa, profiles):
    """Trapezoidal q * horizontal wind integral, from 300 hPa down to ground.

    Hold the lowest above-ground sample constant through the remaining shallow
    layer. Never interpolate through a model value below ground.
    """
    east = np.zeros_like(surface_pa, dtype=float)
    north = np.zeros_like(east)
    previous = None
    for pressure, q, u, v in profiles:
        pressure *= 100
        q = np.where((q >= 0) & (q <= 0.1), q, np.nan)
        if previous is not None:
            top, qu, qv = previous
            depth = np.clip(surface_pa - top, 0, pressure - top) / 9.80665
            east += np.where(depth > 0, depth * np.where(surface_pa >= pressure, (qu + q*u)/2, qu), 0.)
            north += np.where(depth > 0, depth * np.where(surface_pa >= pressure, (qv + q*v)/2, qv), 0.)
        previous = pressure, q*u, q*v
    bottom, qu, qv = previous
    depth = np.maximum(surface_pa - bottom, 0.) / 9.80665
    valid = (surface_pa > 30000) & (surface_pa < 110000)
    return (np.where(valid, east + np.where(depth > 0, depth*qu, 0.), np.nan),
            np.where(valid, north + np.where(depth > 0, depth*qv, 0.), np.nan))


def gfs_samples(grid, data):
    # Include the Pacific and Atlantic approaches as well as Alaska and Hawaii.
    region = ((grid.lat >= 5) & (grid.lat <= 80) &
              ((grid.lon <= -40) | (grid.lon >= 140)))
    lat, lon = grid.lat[region], grid.lon[region]
    profiles = ((p, *(data[name, f"{p} mb"][region] for name in ("SPFH", "UGRD", "VGRD")))
                for p in PRESSURES)
    east, north = vapor_transport(data[SURFACE][region], profiles)
    yield "mslp_hpa", lat, lon, data[MSLP][region] / 100
    yield "ivt_east_kg_m_s", lat, lon, east
    yield "ivt_north_kg_m_s", lat, lon, north
    yield "ivt_kg_m_s", lat, lon, np.hypot(east, north)


def extrema(grid, values, minimum=False, size=16):
    """Return each block's actual extremum coordinates, including ragged edges."""
    height, width = values.shape
    padded = np.pad(values, ((0, -height % size), (0, -width % size)), constant_values=np.nan)
    blocks = padded.reshape(padded.shape[0]//size, size, -1, size).transpose(0, 2, 1, 3)
    flat = blocks.reshape(*blocks.shape[:2], size*size)
    valid = np.isfinite(flat)
    y, x = np.where(valid.any(axis=2))
    if minimum:
        index = np.where(valid, flat, np.inf).argmin(axis=2)[y, x]
    else:
        index = np.where(valid, flat, -np.inf).argmax(axis=2)[y, x]
    pos = y*size + index//size, x*size + index%size
    return grid.lat[pos], grid.lon[pos], values[pos]


def hrrr_samples(grid, data):
    for key, name in [(UH_MAX, "max_updraft_helicity_2_5km_m2_s2"),
                      (UH_MIN, "min_updraft_helicity_2_5km_m2_s2"),
                      (GUST, "gust_m_s"), (REFLECTIVITY, "composite_reflectivity_dbz")]:
        yield name, *extrema(grid, data[key], minimum=key == UH_MIN)
