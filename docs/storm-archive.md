# Bulk storm evidence

The optional collector in `crates/daemon/storms/` downloads national files.
No weather service REST calls, per-station requests or credentials are required.
Storm evidence is for research and contest planning. It never determines settlement.

## Collection

Use Python 3.13 with `crates/daemon/storms/requirements.txt`. Run from that directory.
Start with a private scratch directory outside the daemon spool.

```sh
python -m unittest test_archive
python archive.py ./sample gfs --hours 6
python archive.py ./sample hrrr --hours 6
python archive.py ./sample spc_wind
python archive.py ./sample nws_hazards
```

For regular collection, update the oracle first. Give the collector the daemon's
private data directory as the first argument. Only trusted producers may write
there. The existing daemon signs completed files on its next pending-file pass,
archives them to S3 if configured and applies normal retention. No new signing
key or second uploader is needed. The name is
`YYYY-MM-DD/storms_<UTC collection timestamp>.parquet`. The oracle lists these
files with `GET /files?storms=true`. Ordinary listings, forecast/observation
queries, cache generation and settlement passes exclude them. Stop invoking the
collector to disable collection. No scheduler is installed automatically.

Run GFS and HRRR once per desired model cycle. Each defaults to the latest 00,
06, 12 or 18 UTC cycle at least six hours old. Pin `--cycle YYYYMMDDHH` for replay.
The default horizon is 48 hours. A six-hour pilot bounds first-run cost but
cannot measure 24-hour deepening or multi-day moisture transport. Run
`spc_wind` once daily after the previous noon-to-noon UTC period closes.
Use `--day YYYYMMDD` for a past SPC day. Collect `nws_hazards` shortly before
selection. Its national file can be tens of MiB. The scheduler must allow for
publication lag or give a read-only consumer access to the local spool.
A downstream reader must check the original hazard update time in the receipt.
A 30-minute freshness budget can expire during an hourly upload interval.

The producer serializes runs with a file lock. Completed inputs leave a small
receipt in `.storm-ingest/` keyed by source, cycle and horizon, report day or
15-minute hazard slot. A repeat skips the download even after daemon retention.
A failed run can be retried. Working files stay outside dated directories.
Only closed files within the upload limit are linked into the spool. A crash
between linking and recording completion can leave a second snapshot on retry.
Deduplicate by the `collection` footer key and use the first available snapshot.
Data from a later revision must never be backdated into training.

## Meaning and limits

Each file contains one source. Footer metadata gives `storm_schema`, `source`,
`collection`, `available_at` and JSON `receipts` with URLs and SHA-256 digests.
GRIB ranges are byte offsets with an exclusive end. Use `available_at` for
historical as-of filtering, including for old cycles collected today. For an
external consumer also track when the file was first visible locally.

Each row contains a metric, optional numeric value, UTC cycle or bulletin issue
time, valid instant or onset, and coordinates or a WGS84 polygon. Missing
measurements remain null. The four storm families need different evidence.

| Source | Preserved evidence | Interpretation |
| --- | --- | --- |
| [GFS](https://www.nco.ncep.noaa.gov/pmb/products/gfs/) | One-degree pressure in hPa every six hours, 5–80°N from 140°E across the Pacific to 40°W | Track the same low before computing the [latitude-dependent pressure fall](https://oceanservice.noaa.gov/facts/bombogenesis.html). A single pressure minimum cannot establish bombogenesis. |
| GFS | Integrated vapor transport, east and north components and magnitude in kg m⁻¹ s⁻¹ | Approximate [the vertical integral](https://repository.library.noaa.gov/view/noaa/75415/noaa_75415_DS1.pdf) of humidity times wind divided by gravity from 300 hPa to the surface. Use 17 pressure levels and extend the lowest above-ground sample to the surface. An atmospheric river also requires spatial coherence and duration. |
| [HRRR CONUS](https://www.nco.ncep.noaa.gov/pmb/products/hrrr/) | Hourly 2–5 km updraft helicity extrema in m² s⁻², simulated composite reflectivity in dBZ and gust in m/s | Preserve separate extremum locations per 16 by 16 native cells, roughly 48 km. Helicity spans the preceding hour. Gust and reflectivity are snapshots. Colocation and persistence need verification before inferring a [supercell](https://www.weather.gov/ama/supercell). |
| [SPC preliminary reports](https://www.spc.noaa.gov/climo/reports/) | UTC report time, coordinates and raw reported wind speed, with unknown speed null | Reports are retrospective. They help reconstruct a [derecho damage track](https://www.noaa.gov/jetstream/derechos) alongside radar evidence. Never use later reports as forecast features. |
| [NWS national map](https://tgftp.nws.noaa.gov/SL.us008001/DF.sha/DC.cap/DS.WWA/) | Operational polygons as WKB with CAP ID, product, issue, onset, expiration and end | One bulletin may span multiple polygons. Message freshness and hazard validity are separate. Each map replaces the prior snapshot. No alert links are followed. |

Example archive inspection with DuckDB

```sql
SELECT source, cycle, valid_at, metric, count(value), min(value), max(value)
FROM read_parquet('sample/*/storms_*.parquet')
GROUP BY ALL ORDER BY source, valid_at, metric;
```
