import io
import tarfile
import tempfile
import unittest
from datetime import datetime, UTC
from pathlib import Path

import numpy as np
import pyarrow.parquet as pq
import shapefile

import archive
import bulk
import hazards

CYCLE = datetime(2026, 12, 22, 12, tzinfo=UTC)
NOW = datetime(2026, 12, 23, 18, tzinfo=UTC)


class StormTests(unittest.TestCase):
    def test_inventory_requires_the_cycle_and_every_requested_range(self):
        idx = b"1:0:d=2026122212:GUST:surface:6 hour fcst:\n2:30:d=2026122212:UGRD:10 m:6 hour fcst:\n"
        self.assertEqual(bulk.inventory(idx, CYCLE, {bulk.GUST}), {bulk.GUST: (0, 30)})
        with self.assertRaises(ValueError):
            bulk.inventory(idx, NOW, {bulk.GUST})
        with self.assertRaises(ValueError):
            bulk.inventory(idx, CYCLE, {bulk.REFLECTIVITY})
        with self.assertRaises(ValueError):
            bulk.decode(b"GRIB", CYCLE, 6, None, bulk.GUST)

    def test_ivt_integrates_components_and_excludes_below_ground_values(self):
        surface = np.array([100000., 90000., np.nan, 95000.])
        q = np.full(4, .01)
        u = np.full(4, 10.)
        v = -u
        below = np.array([10., 800., 800., 800.])
        east, north = bulk.vapor_transport(surface, [(300,q,u,v),(900,q,u,v),(1000,q,below,v)])
        np.testing.assert_allclose(east, np.array([7000., 6000., np.nan, 6500.]) / 9.80665)
        np.testing.assert_allclose(north, -east)

    def test_extrema_keep_the_location_and_skip_missing_blocks(self):
        data = np.array([[1., 3., np.nan], [2., -2., np.nan], [5., 1., 6.]])
        grid = bulk.Grid(*np.indices(data.shape), "test")
        lat, lon, peaks = bulk.extrema(grid, data, size=2)
        np.testing.assert_equal(lat, [0, 2, 2])
        np.testing.assert_equal(lon, [1, 0, 2])
        np.testing.assert_equal(peaks, [3., 5., 6.])
        np.testing.assert_equal(bulk.extrema(grid, data, True, 2)[2], [-2., 1., 6.])

    def test_utc_report_rollover_null_speed_and_no_repeated_download(self):
        def fetch(url, limit):
            self.assertTrue(url.endswith("261222_rpts_wind.csv"))
            return b"Time,Speed,Lat,Lon\n2305,60,30,-95\n0015,UNK,40,-100\n"
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            path = archive.collect(root, "spc_wind", "key",
                                   lambda r: archive.reports(CYCLE, r, fetch), lambda: NOW)
            self.assertEqual(path.parent.name, "2026-12-23")
            self.assertEqual(archive.collect(root, "spc_wind", "key", self.fail), path)
            table = pq.read_table(path)
            self.assertEqual(table["value"].to_pylist(), [60., None])
            self.assertEqual([t.day for t in table["valid_at"].to_pylist()], [22,23])
            self.assertEqual(table["cycle"].null_count, 2)
            self.assertEqual(pq.read_metadata(path).metadata[b"source"], b"spc_wind")

    def test_partial_runs_never_enter_the_publisher_spool(self):
        def broken(receipts):
            yield from archive.reports(CYCLE, receipts, lambda *_: b"Time,Lat,Lon,Speed\n1215,30,-80,62")
            raise ValueError("late read failed")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            with self.assertRaises(ValueError):
                archive.collect(root, "spc_wind", "partial", broken)
            self.assertFalse(list(root.rglob("*.parquet")))
            self.assertFalse(list(root.rglob("*.done")))

    def test_operational_warning_is_archived_but_test_and_cancel_are_not(self):
        with tempfile.TemporaryDirectory() as root:
            with shapefile.Writer(str(Path(root) / "current_hazards")) as writer:
                for key in ["CAP_ID", "VTEC", "PROD_TYPE", "ISSUANCE", "EXPIRATION", "ONSET", "ENDS"]:
                    writer.field(key, "C")
                for code in ["/O.NEW.", "/T.NEW.", "/O.CAN."]:
                    writer.poly([[[-73,40],[-73,45],[-69,45],[-69,40],[-73,40]]])
                    writer.record("id", code, "Tornado Warning", CYCLE.isoformat(),
                                  "2026-12-23T19:00:00Z", "", "")
            content = io.BytesIO()
            with tarfile.open(fileobj=content, mode="w:gz") as out:
                for path in Path(root).glob("current_hazards.*"):
                    out.add(path, arcname=path.name)
            content.seek(0)
            records = list(hazards.polygons(content, NOW))
            self.assertEqual([r["metric"] for r in records], ["Tornado Warning"])
            self.assertTrue(records[0]["geometry_wkb"])
