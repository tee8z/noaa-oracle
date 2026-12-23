"""Archive a national NWS hazard map, including warnings excluded by contest policy."""
from datetime import UTC, datetime
from email.utils import parsedate_to_datetime
import hashlib
from pathlib import Path
import tarfile
import tempfile
from urllib.request import Request, urlopen

import pyarrow as pa
import shapefile
from shapely.geometry import shape

from archive import SCHEMA
from bulk import MIB

NWS = "https://tgftp.nws.noaa.gov/SL.us008001/DF.sha/DC.cap/DS.WWA/current_hazards.tar.gz"


def parse_time(value):
    stamp = datetime.fromisoformat(value)
    if stamp.tzinfo is None:
        raise ValueError("missing hazard time zone")
    return stamp.astimezone(UTC)


def polygons(stream, updated):
    # Never extract arbitrary archive paths or follow the per-alert URL column.
    with tempfile.TemporaryDirectory() as directory:
        remaining = 256 * MIB
        expected = {f"current_hazards.{ext}" for ext in ("shp", "dbf", "shx")}
        with tarfile.open(fileobj=stream, mode="r|gz") as archive:
            for member in archive:
                remaining -= member.size
                if remaining < 0 or not member.isfile():
                    raise ValueError("invalid hazards archive")
                if member.name in expected:
                    expected.remove(member.name)
                    with archive.extractfile(member) as src, (Path(directory) / member.name).open("xb") as out:
                        while chunk := src.read(65536):
                            out.write(chunk)
        if expected:
            raise ValueError("incomplete hazards archive")
        with shapefile.Reader(str(Path(directory) / "current_hazards.shp")) as reader:
            for entry in reader.iterShapeRecords():
                r = entry.record
                if not r["CAP_ID"] or not r["VTEC"].startswith(("/O.NEW.", "/O.CON.", "/O.EXT.",
                                                               "/O.EXA.", "/O.EXB.", "/O.COR.")):
                    continue
                issued, expires = parse_time(r["ISSUANCE"]), parse_time(r["EXPIRATION"])
                start = parse_time(r["ONSET"] or r["ISSUANCE"])
                end = parse_time(r["ENDS"] or r["EXPIRATION"])
                if issued > updated or expires <= updated or end <= max(updated, start):
                    continue
                if entry.shape.shapeType == shapefile.NULL:
                    continue
                geometry = shape(entry.shape.__geo_interface__)
                if geometry.geom_type not in ("MultiPolygon", "Polygon") or geometry.is_empty:
                    continue
                yield dict(source="nws_hazards", cycle=issued, valid_at=start, ends_at=end,
                           expires_at=expires, message_id=r["CAP_ID"], metric=r["PROD_TYPE"],
                           geometry_wkb=geometry.wkb)


def latest(receipts):
    request = Request(NWS, headers={"User-Agent": "noaa-oracle-bulk/1 (https://github.com/tee8z/noaa-oracle)"})
    with tempfile.TemporaryFile() as spool:
        digest = hashlib.sha256()
        with urlopen(request, timeout=60) as response:
            updated = parsedate_to_datetime(response.headers["Last-Modified"])
            if not 0 <= (datetime.now(UTC) - updated).total_seconds() <= 1800:
                raise ValueError("stale or future NWS archive")
            while chunk := response.read(65536):
                if spool.tell() + len(chunk) > 128 * MIB:
                    raise ValueError("oversized national hazard map")
                digest.update(chunk)
                spool.write(chunk)
        receipts.append(dict(url=NWS, updated=updated.isoformat(), sha256=digest.hexdigest()))
        spool.seek(0)
        rows = []
        for record in polygons(spool, updated):
            rows.append(record)
            if len(rows) == 128:
                yield pa.Table.from_pylist(rows, schema=SCHEMA)
                rows.clear()
        if rows:
            yield pa.Table.from_pylist(rows, schema=SCHEMA)
