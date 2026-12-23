"""One opt-in bulk producer. Only closed, validated files enter the daemon spool."""
import argparse
import csv
from datetime import datetime, timedelta, UTC
import fcntl
import hashlib
import io
import json
import os
from pathlib import Path
import tempfile

import numpy as np
import pyarrow as pa
import pyarrow.parquet as pq

import bulk

TIME = pa.timestamp("s", tz="UTC")
SCHEMA = pa.schema([
    ("source", pa.string()), ("cycle", TIME), ("valid_at", TIME),
    ("latitude", pa.float32()), ("longitude", pa.float32()),
    ("metric", pa.string()), ("value", pa.float32()),
    ("message_id", pa.string()), ("expires_at", TIME), ("ends_at", TIME),
    ("geometry_wkb", pa.binary()),
], metadata={b"storm_schema": b"1"})


def model(source, cycle, hours, receipts, fetch=bulk.download):
    template, groups, samples, step = {
        "gfs": (bulk.GFS, bulk.GFS_GROUPS, bulk.gfs_samples, 6),
        "hrrr": (bulk.HRRR, bulk.HRRR_GROUPS, bulk.hrrr_samples, 1),
    }[source]
    grid = None
    for lead in range(step, hours + 1, step):
        grid, fields, receipt = bulk.fields(template, cycle, lead, groups, grid, fetch)
        receipts.append(receipt)
        valid = cycle + timedelta(hours=lead)
        for metric, lat, lon, values in samples(grid, fields):
            mask = np.isfinite(values) & np.isfinite(lat) & np.isfinite(lon)
            n = int(mask.sum())
            if not n:
                raise ValueError(f"empty {metric} at f{lead}")
            yield pa.Table.from_arrays([
                pa.repeat(source, n), pa.repeat(pa.scalar(cycle, TIME), n),
                pa.repeat(pa.scalar(valid, TIME), n),
                pa.array(lat[mask], type=pa.float32()), pa.array(lon[mask], type=pa.float32()),
                pa.repeat(metric, n), pa.array(values[mask], type=pa.float32()),
                *(pa.nulls(n, field.type) for field in list(SCHEMA)[7:]),
            ], schema=SCHEMA)
        del fields


def reports(day, receipts, fetch=bulk.download):
    url = bulk.REPORTS.format(day)
    body = fetch(url, 4 * bulk.MIB)
    receipts.append({"url": url, "sha256": hashlib.sha256(body).hexdigest()})
    data = csv.DictReader(io.StringIO(body.decode("latin1")))
    if not {"Time", "Lat", "Lon", "Speed"}.issubset(data.fieldnames or []):
        raise ValueError("invalid SPC report header")
    rows = []
    for item in data:
        clock = datetime.strptime(item["Time"].zfill(4), "%H%M")
        valid = day.replace(hour=clock.hour, minute=clock.minute)
        if clock.hour < 12:
            valid += timedelta(days=1)
        lat, lon = float(item["Lat"]), float(item["Lon"])
        speed = None if item["Speed"] in ("UNK", "") else float(item["Speed"])
        if not (-90 <= lat <= 90 and -180 <= lon <= 180 and (speed is None or 0 <= speed <= 350)):
            raise ValueError("invalid SPC location or wind")
        rows.append(dict(source="spc_wind", valid_at=valid, latitude=lat, longitude=lon,
                         metric="reported_speed", value=speed))
    yield pa.Table.from_pylist(rows, schema=SCHEMA)


def collect(directory, source, key, batches, clock=lambda: datetime.now(UTC)):
    """Keep incomplete data outside the publisher's date directories."""
    state = directory / ".storm-ingest"
    state.mkdir(parents=True, exist_ok=True)
    marker = state / f"{key}.done"
    with (state / "lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        if marker.exists():
            return directory / marker.read_text()
        receipts = []
        with tempfile.TemporaryDirectory(dir=state) as tmp:
            pending = Path(tmp) / "writing.partial"
            with pq.ParquetWriter(pending, SCHEMA, compression="zstd", compression_level=3,
                                  write_statistics=True) as writer:
                for batch in batches(receipts):
                    writer.write_table(batch)
                if not receipts:
                    raise ValueError("no input files")
                acquired = clock()
                writer.add_key_value_metadata({
                    "source": source, "collection": key, "available_at": acquired.isoformat(),
                    "receipts": json.dumps(receipts, separators=(",", ":")),
                })
            if pending.stat().st_size > 128 * bulk.MIB:
                raise ValueError("file exceeds the daemon upload limit")
            footer = pq.read_metadata(pending)
            if not footer.num_rows and source not in ("spc_wind", "nws_hazards"):
                raise ValueError("empty forecast")
            with pending.open("rb") as stream:
                os.fsync(stream.fileno())
            stamp = acquired.strftime("%Y-%m-%dT%H:%M:%S.%fZ")
            relative = Path(stamp[:10]) / f"storms_{stamp}.parquet"
            target = directory / relative
            target.parent.mkdir(exist_ok=True)
            # Atomic, no-clobber publication, even if the daemon is scanning.
            os.link(pending, target)
            receipt = Path(tmp) / "complete"
            receipt.write_text(str(relative))
            os.replace(receipt, marker)
            return target


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("directory", type=Path)
    commands = parser.add_subparsers(dest="source", required=True)
    for source in ("gfs", "hrrr"):
        cmd = commands.add_parser(source)
        cmd.add_argument("--cycle", help="UTC YYYYMMDDHH, default latest synoptic run at least six hours old")
        cmd.add_argument("--hours", type=int, choices=range(6, 49, 6), default=48)
    cmd = commands.add_parser("spc_wind")
    cmd.add_argument("--day", help="YYYYMMDD of a completed 12 UTC day")
    commands.add_parser("nws_hazards")
    args = parser.parse_args()
    now = datetime.now(UTC)
    if args.source == "nws_hazards":
        import hazards
        key = f"nws-{int(now.timestamp()) // 900}"
        batches = hazards.latest
    elif args.source == "spc_wind":
        noon = now.replace(hour=12, minute=0, second=0, microsecond=0)
        day = (datetime.strptime(args.day, "%Y%m%d").replace(tzinfo=UTC, hour=12)
               if args.day else noon - timedelta(days=1 if now >= noon else 2))
        if day + timedelta(days=1) > now:
            parser.error("only completed SPC days can be archived")
        key = f"spc-wind-{day:%Y%m%d}"
        def batches(receipts):
            return reports(day, receipts)
    else:
        cycle = (datetime.strptime(args.cycle, "%Y%m%d%H").replace(tzinfo=UTC) if args.cycle
                 else now.replace(hour=now.hour // 6 * 6, minute=0, second=0, microsecond=0)
                 - timedelta(hours=6))
        if cycle.hour % 6 or cycle > now:
            parser.error("expected a past 00, 06, 12 or 18 UTC cycle")
        key = f"{args.source}-{cycle:%Y%m%d%H}-{args.hours}"
        def batches(receipts):
            return model(args.source, cycle, args.hours, receipts)
    print(collect(args.directory, args.source, key, batches))


if __name__ == "__main__":
    main()
