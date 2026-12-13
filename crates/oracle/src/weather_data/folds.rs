//! Files holding, for each station and forecast period, the row a query
//! would pick from the forecast files published in one span of time: a UTC
//! day, or a quarter of one (six hours).
//!
//! A forecast query picks, per station and period, the row of the newest
//! issue, then the newest publication, then the largest values (see
//! [`super::DEDUPE_ORDER`]). That is the maximum under one total order, so
//! it can be taken in stages: first over a span's files, then over those
//! results and any other rows. A span's fold therefore stands in for its
//! files in any query that reads every row of every one of them: each file
//! was published inside the query's publication window, and all its issue
//! times lie inside the query's issue window. Otherwise the query reads the
//! files themselves, so results never depend on which folds exist.
//!
//! A query uses a day's fold where it can, else the folds of the day's
//! quarters, else single files. A week of issues is then about eight
//! small files instead of 170 large ones, and a reader's local day, which
//! starts at some hour of a UTC day, needs at most five hours of single
//! files at either end. A fold keeps about one row in twenty of its files,
//! sorted by station.
//!
//! Folds are written from the derived copies (see [`super::derived`]) and
//! extended as each upload arrives. `<span>.json` names a span's fold file
//! and the files folded into it with their issue times. Both are replaced
//! by renaming, so a reader sees a complete fold or the previous one. A
//! replaced fold file is deleted ten minutes later, after any query that
//! read the previous manifest has finished.

use super::{DEDUPE_ORDER, Error, FORECAST_ROW_COLUMNS, open_connection, sql_string_list};
use crate::file_access::ParquetFileName;
use duckdb::Connection;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use time::{Date, OffsetDateTime};

/// Names the folds' layout. Change it whenever their columns, types or
/// order change; folds of other versions are then deleted once idle.
const VERSION: &str = "folds-v2-native-intervals";

/// Rows per row group, as in the copies: a station's periods of one span
/// are one or two groups.
const ROW_GROUP_SIZE: usize = 4096;

/// How long a replaced fold file stays readable.
const RETIRED: Duration = Duration::from_secs(10 * 60);

/// Stations folded at a time. The grouping holds a row per station and
/// period, about 200 a day per station, so a batch stays well inside the
/// connection's memory limit where a whole day of 3,900 stations does not.
const STATIONS_PER_BATCH: usize = 512;

/// The publication times folded together: a day, or its quarter
/// `0..4` (hours `6 * quarter` up to `6 * quarter + 6`), both in the
/// offset of the file names, which the daemon writes in UTC.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct Span {
    day: Date,
    quarter: Option<u8>,
}

impl Span {
    fn day(file: &ParquetFileName) -> Self {
        Self {
            day: file.generated_at.date(),
            quarter: None,
        }
    }

    fn quarter(file: &ParquetFileName) -> Self {
        Self {
            day: file.generated_at.date(),
            quarter: Some(file.generated_at.hour() / 6),
        }
    }

    /// `2026-09-23` for a day, `2026-09-23T06` for its second quarter.
    fn name(&self) -> String {
        match self.quarter {
            None => self.day.to_string(),
            Some(quarter) => format!("{}T{:02}", self.day, quarter * 6),
        }
    }
}

/// A folded file and the range of issue times in it; none for a file
/// without issue times, whose rows no query reads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Source {
    name: String,
    #[serde(with = "time::serde::rfc3339::option")]
    first_issue: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    last_issue: Option<OffsetDateTime>,
}

impl Source {
    /// Every row of the file was issued in `from..=to`.
    fn inside(&self, (from, to): (OffsetDateTime, OffsetDateTime)) -> bool {
        self.first_issue.is_none_or(|first| from <= first)
            && self.last_issue.is_none_or(|last| last <= to)
    }

    /// No row of the file was issued in `from..=to`.
    fn outside(&self, (from, to): (OffsetDateTime, OffsetDateTime)) -> bool {
        match (self.first_issue, self.last_issue) {
            (Some(first), Some(last)) => last < from || to < first,
            _ => true,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Manifest {
    file: String,
    /// Sorted by name.
    sources: Vec<Source>,
}

/// What a forecast query reads: folds, and single files by name.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Plan {
    pub folds: Vec<String>,
    pub files: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct Folds {
    parent: PathBuf,
    root: PathBuf,
}

impl Folds {
    /// Folds kept under `directory`, e.g. `<weather dir>/derived`.
    pub fn new(directory: &Path) -> Self {
        Self {
            parent: directory.to_path_buf(),
            root: directory.join(VERSION),
        }
    }

    fn manifest_path(&self, span: Span) -> PathBuf {
        self.root.join(format!("{}.json", span.name()))
    }

    /// The span's manifest, if its fold file exists.
    fn manifest(&self, span: Span) -> Option<Manifest> {
        let manifest: Manifest =
            serde_json::from_slice(&fs::read(self.manifest_path(span)).ok()?).ok()?;
        let valid = manifest.file.starts_with(&format!("{}-", span.name()))
            && manifest.file.ends_with(".parquet")
            && manifest
                .file
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
            && self.root.join(&manifest.file).is_file();
        valid.then_some(manifest)
    }

    /// Which folds and single files hold the rows of the forecast files
    /// `names` (those published in the query's publication window) that
    /// were issued in `issued`. Files whose rows were all issued outside
    /// that window are left out when a manifest says so.
    pub(super) fn plan(
        &self,
        names: Vec<String>,
        (issued_from, issued_to): (OffsetDateTime, OffsetDateTime),
    ) -> Plan {
        // Copies and folds record a name as the file access writes it.
        let mut days = BTreeMap::<Span, Vec<ParquetFileName>>::new();
        for name in names {
            if let Ok(file) = ParquetFileName::parse(&name) {
                days.entry(Span::day(&file)).or_default().push(file);
            }
        }
        let window = (issued_from, issued_to);
        let mut plan = Plan::default();
        for (day, files) in days {
            let mut known = HashMap::new();
            let rest = self.use_fold(day, files, window, &mut plan, &mut known);
            let mut quarters = BTreeMap::<Span, Vec<ParquetFileName>>::new();
            for file in rest {
                quarters.entry(Span::quarter(&file)).or_default().push(file);
            }
            for (quarter, files) in quarters {
                for file in self.use_fold(quarter, files, window, &mut plan, &mut known) {
                    let name = file.to_string();
                    if !known
                        .get(&name)
                        .is_some_and(|source: &Source| source.outside(window))
                    {
                        plan.files.push(name);
                    }
                }
            }
        }
        plan
    }

    /// Adds `span`'s fold to `plan` if every file in it is wholly inside
    /// the query, and returns the `listed` files it does not cover. Records
    /// the files its manifest knows in `known`.
    fn use_fold(
        &self,
        span: Span,
        listed: Vec<ParquetFileName>,
        window: (OffsetDateTime, OffsetDateTime),
        plan: &mut Plan,
        known: &mut HashMap<String, Source>,
    ) -> Vec<ParquetFileName> {
        let Some(manifest) = self.manifest(span) else {
            return listed;
        };
        for source in &manifest.sources {
            known.insert(source.name.clone(), source.clone());
        }
        let names: HashSet<String> = listed.iter().map(ToString::to_string).collect();
        let inside = manifest
            .sources
            .iter()
            .all(|source| names.contains(&source.name) && source.inside(window));
        if !inside {
            return listed;
        }
        plan.folds.push(
            self.root
                .join(&manifest.file)
                .to_string_lossy()
                .into_owned(),
        );
        let folded: HashSet<&str> = manifest
            .sources
            .iter()
            .map(|source| source.name.as_str())
            .collect();
        listed
            .into_iter()
            .filter(|file| !folded.contains(file.to_string().as_str()))
            .collect()
    }

    /// Folds each day and each quarter of the copied forecast files,
    /// `(file, copy path)`, extending current folds where they cover some
    /// of them. Returns how many folds were written. Blocks; run it off the
    /// async runtime.
    pub(super) fn fold_all(&self, copies: &[(ParquetFileName, String)]) -> Result<usize, Error> {
        let mut spans = BTreeMap::<Span, Vec<(String, String)>>::new();
        for (file, copy) in copies {
            for span in [Span::day(file), Span::quarter(file)] {
                spans
                    .entry(span)
                    .or_default()
                    .push((file.to_string(), copy.clone()));
            }
        }
        let mut written = 0;
        // Newest first: current pages read the newest files.
        for (span, copies) in spans.into_iter().rev() {
            if self.fold(span, copies)? {
                written += 1;
            }
        }
        Ok(written)
    }

    /// Folds a span's copied files, `(name, copy path)`. Returns whether a
    /// new fold was written.
    fn fold(&self, span: Span, mut copies: Vec<(String, String)>) -> Result<bool, Error> {
        copies.sort();
        copies.dedup();
        let current = self.manifest(span).filter(|manifest| {
            manifest
                .sources
                .iter()
                .all(|source| copies.iter().any(|(name, _)| *name == source.name))
        });
        let folded: HashSet<&str> = current
            .iter()
            .flat_map(|manifest| manifest.sources.iter().map(|source| source.name.as_str()))
            .collect();
        let added: Vec<_> = copies
            .iter()
            .filter(|(name, _)| !folded.contains(name.as_str()))
            .collect();
        if added.is_empty() {
            return Ok(false);
        }
        fs::create_dir_all(&self.root)?;
        let connection = open_connection()?;
        let added_paths: Vec<String> = added.iter().map(|(_, path)| path.clone()).collect();

        let ranges = source_ranges(&connection, &added_paths)?;
        let at = |nanos: Option<i64>| {
            nanos
                .map(|nanos| OffsetDateTime::from_unix_timestamp_nanos(i128::from(nanos)))
                .transpose()
                .map_err(|error| io::Error::other(error.to_string()))
        };
        let mut sources = current
            .as_ref()
            .map(|manifest| manifest.sources.clone())
            .unwrap_or_default();
        for (name, _) in &added {
            let (first, last) = ranges
                .iter()
                .find(|range| {
                    range
                        .source
                        .as_deref()
                        .and_then(|source| source.rsplit('/').next())
                        == Some(name.as_str())
                })
                .map(|range| (range.first, range.last))
                .unwrap_or_default();
            sources.push(Source {
                name: name.clone(),
                first_issue: at(first)?,
                last_issue: at(last)?,
            });
        }
        sources.sort_by(|a, b| a.name.cmp(&b.name));

        // Quarters were built first by fold_all. On a cold start, reduce the
        // full day from those winners instead of retaining every hourly row
        // again in the ordered aggregate. Its maximum is associative under
        // DEDUPE_ORDER; only an exact set of source files can stand in here.
        let mut inputs = if current.is_none() && span.quarter.is_none() {
            self.initial_day_inputs(&copies)
        } else {
            added_paths
        };
        if let Some(manifest) = &current {
            inputs.push(
                self.root
                    .join(&manifest.file)
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        let key: String = Sha256::digest(
            sources
                .iter()
                .map(|source| source.name.as_str())
                .collect::<Vec<_>>()
                .join("\n")
                .as_bytes(),
        )
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect();
        let file = format!("{}-{key}.parquet", span.name());
        let scratch = self
            .root
            .join(format!(".{file}.{}.tmp", uuid::Uuid::now_v7()));
        let folded = publish_fold(connection, &inputs, &scratch, &self.root.join(&file));
        let _ = fs::remove_dir_all(&scratch);
        folded?;

        let manifest = Manifest { file, sources };
        let temporary = self.root.join(format!(
            ".{}.json.{}.tmp",
            span.name(),
            uuid::Uuid::now_v7()
        ));
        fs::write(
            &temporary,
            serde_json::to_vec(&manifest).map_err(io::Error::other)?,
        )?;
        fs::rename(&temporary, self.manifest_path(span))?;
        // A query may have just read the previous manifest: start the
        // previous file's retirement now, however old it is.
        if let Some(previous) = current
            && previous.file != manifest.file
        {
            let _ = fs::File::open(self.root.join(previous.file))
                .and_then(|file| file.set_modified(SystemTime::now()));
        }
        Ok(true)
    }

    fn initial_day_inputs(&self, copies: &[(String, String)]) -> Vec<String> {
        let mut quarters = BTreeMap::<Span, Vec<(&str, &str)>>::new();
        let mut inputs = vec![];
        for (name, path) in copies {
            match ParquetFileName::parse(name) {
                Ok(file) => quarters
                    .entry(Span::quarter(&file))
                    .or_default()
                    .push((name, path)),
                Err(_) => inputs.push(path.clone()),
            }
        }
        for (quarter, copies) in quarters {
            let names: HashSet<_> = copies.iter().map(|(name, _)| *name).collect();
            let prepared = self.manifest(quarter).filter(|manifest| {
                let covered: HashSet<_> = manifest
                    .sources
                    .iter()
                    .map(|source| source.name.as_str())
                    .collect();
                covered == names
            });
            if let Some(manifest) = prepared {
                inputs.push(self.root.join(manifest.file).to_string_lossy().into_owned());
            } else {
                inputs.extend(copies.into_iter().map(|(_, path)| path.to_owned()));
            }
        }
        inputs
    }

    /// Deletes folds of days before `oldest`, idle folds of other versions,
    /// retired fold files and temporary files of interrupted folds.
    pub fn prune(&self, oldest: Date) -> io::Result<()> {
        super::derived::prune_other_versions(&self.parent, "folds-", &self.root)?;
        let Ok(entries) = fs::read_dir(&self.root) else {
            return Ok(());
        };
        let format = time::macros::format_description!("[year]-[month]-[day]");
        let day_of = |name: &str| name.get(..10).and_then(|day| Date::parse(day, format).ok());
        let mut current = HashSet::new();
        let mut files = vec![];
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".json") && !name.starts_with('.') {
                if day_of(&name).is_none_or(|day| day < oldest) {
                    fs::remove_file(entry.path())?;
                } else if let Ok(bytes) = fs::read(entry.path())
                    && let Ok(manifest) = serde_json::from_slice::<Manifest>(&bytes)
                {
                    current.insert(manifest.file);
                }
            } else {
                files.push((name, entry));
            }
        }
        for (name, entry) in files {
            let age = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .unwrap_or_default();
            let fold = name.ends_with(".parquet");
            let old_day = fold && day_of(&name).is_none_or(|day| day < oldest);
            let retired = fold && !current.contains(&name) && age > RETIRED;
            let abandoned = name.ends_with(".tmp") && age > Duration::from_secs(60 * 60);
            if old_day || retired {
                let _ = fs::remove_file(entry.path());
            } else if abandoned {
                let _ = fs::remove_dir_all(entry.path()).or_else(|_| fs::remove_file(entry.path()));
            }
        }
        Ok(())
    }
}

struct SourceRange {
    source: Option<String>,
    first: Option<i64>,
    last: Option<i64>,
}

/// Read source issue ranges with a statement that ends before folding starts.
fn source_ranges(connection: &Connection, paths: &[String]) -> Result<Vec<SourceRange>, Error> {
    let mut statement = connection.prepare(&format!(
        "SELECT source, epoch_ns(min(generated_ts)), epoch_ns(max(generated_ts))
         FROM read_parquet([{}]) GROUP BY source",
        sql_string_list(paths)
    ))?;
    Ok(statement
        .query_map([], |row| {
            Ok(SourceRange {
                source: row.get(0)?,
                first: row.get(1)?,
                last: row.get(2)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?)
}

/// Own the connection through writing and rename. On success or failure its
/// temporary files are released before the caller removes the scratch directory.
fn publish_fold(
    connection: Connection,
    inputs: &[String],
    scratch: &Path,
    target: &Path,
) -> Result<(), Error> {
    fold_rows(&connection, inputs, scratch)?;
    // Concurrent writers publish identical folds through an atomic replacement.
    fs::rename(scratch.join("fold.parquet"), target)?;
    Ok(())
}

fn fold_station_ids(connection: &Connection, inputs: &str) -> Result<Vec<String>, Error> {
    let mut statement = connection.prepare(&format!(
        "SELECT DISTINCT station_id FROM read_parquet([{inputs}])
         WHERE station_id IS NOT NULL ORDER BY station_id"
    ))?;
    Ok(statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?)
}

/// Writes `<scratch>/fold.parquet`: for each station and period in the
/// forecast rows of `inputs` (copies or folds, which share their columns),
/// the row a query picks, sorted by station and period. Stations are folded
/// in batches into part files, which are then joined in order.
fn fold_rows(connection: &Connection, inputs: &[String], scratch: &Path) -> Result<(), Error> {
    fs::create_dir_all(scratch)?;
    let inputs = sql_string_list(inputs);
    let stations = fold_station_ids(connection, &inputs)?;
    let quoted = |station: &str| format!("'{}'", station.replace('\'', "''"));
    let mut batches: Vec<String> = stations
        .chunks(STATIONS_PER_BATCH)
        .map(|batch| {
            format!(
                "station_id BETWEEN {} AND {}",
                quoted(&batch[0]),
                quoted(&batch[batch.len() - 1])
            )
        })
        .collect();
    // Rows without a station stay in the fold, as they stay in queries.
    batches.push("station_id IS NULL".to_owned());
    let mut parts = vec![];
    for (index, stations) in batches.iter().enumerate() {
        let part = scratch.join(format!("part-{index:05}.parquet"));
        connection.execute_batch(&format!(
            "COPY (
                SELECT station_id, begin_ts, end_ts, picked.*
                FROM (
                    SELECT station_id, begin_ts, end_ts,
                        FIRST(STRUCT_PACK(generated_ts, published_ts, source, min_temp, max_temp,
                            wind_speed, wind_direction, relative_humidity_max, relative_humidity_min,
                            precip_chance, liquid_precipitation_amt, snow_amt, snow_ratio, ice_amt, forecast_interval_version, interval_kind, source_url, source_received_at, source_xml_sha256, source_location, source_layouts, quality_status, quality_reason)
                            ORDER BY {DEDUPE_ORDER}) AS picked
                    FROM (SELECT {FORECAST_ROW_COLUMNS} FROM read_parquet([{inputs}]) WHERE {stations})
                    GROUP BY station_id, begin_ts, end_ts
                )
                ORDER BY station_id, begin_ts, end_ts
             ) TO '{}' (FORMAT PARQUET, COMPRESSION ZSTD, ROW_GROUP_SIZE {ROW_GROUP_SIZE})",
            part.to_string_lossy().replace('\'', "''")
        ))?;
        parts.push(part.to_string_lossy().into_owned());
    }
    // Read in order, the parts keep the fold sorted by station.
    connection.execute_batch(&format!(
        "SET preserve_insertion_order = true;
         COPY (SELECT * FROM read_parquet([{}]))
         TO '{}' (FORMAT PARQUET, COMPRESSION ZSTD, ROW_GROUP_SIZE {ROW_GROUP_SIZE})",
        sql_string_list(&parts),
        scratch
            .join("fold.parquet")
            .to_string_lossy()
            .replace('\'', "''")
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cold_day_uses_quarter_winners_only_for_the_exact_source_set() {
        let directory = tempfile::tempdir().unwrap();
        let folds = Folds::new(directory.path());
        fs::create_dir_all(&folds.root).unwrap();
        let first = "forecasts_2026-10-08T00:00:00Z.parquet";
        let second = "forecasts_2026-10-08T01:00:00Z.parquet";
        let later = "forecasts_2026-10-08T06:00:00Z.parquet";
        let copies = vec![
            (first.into(), "/copies/a".into()),
            (second.into(), "/copies/b".into()),
            (later.into(), "/copies/c".into()),
        ];
        let quarter = Span::quarter(&ParquetFileName::parse(first).unwrap());
        let file = "2026-10-08T00-test.parquet";
        let path = folds.root.join(file);
        // Selection checks publication completeness; SQL equivalence is covered
        // by forecasts_match_the_previous_query_from_files_copies_and_folds.
        fs::write(&path, b"").unwrap();
        let publish = |names: &[&str]| {
            let manifest = Manifest {
                file: file.into(),
                sources: names
                    .iter()
                    .map(|name| Source {
                        name: (*name).into(),
                        first_issue: None,
                        last_issue: None,
                    })
                    .collect(),
            };
            fs::write(
                folds.manifest_path(quarter),
                serde_json::to_vec(&manifest).unwrap(),
            )
            .unwrap();
        };
        publish(&[first, second]);
        assert_eq!(
            folds.initial_day_inputs(&copies),
            vec![path.to_string_lossy().into_owned(), "/copies/c".into()]
        );
        for names in [
            vec![first],
            vec![first, second, "forecasts_2026-10-08T02:00:00Z.parquet"],
        ] {
            publish(&names);
            assert_eq!(
                folds.initial_day_inputs(&copies),
                vec!["/copies/a", "/copies/b", "/copies/c"]
            );
        }
        publish(&[first, second]);
        fs::remove_file(&path).unwrap();
        assert_eq!(
            folds.initial_day_inputs(&copies),
            vec!["/copies/a", "/copies/b", "/copies/c"]
        );
    }

    #[test]
    fn fold_all_and_manifest_fail_closed_on_corrupt_sources_and_manifests() {
        let dir = tempfile::tempdir().unwrap();
        let folds = Folds::new(&dir.path().join("derived"));

        // Corrupt copy Parquet file causes fold_all to error cleanly with no leaked manifest or tmp.
        let file = ParquetFileName::parse("forecasts_2026-10-08T01:00:00Z.parquet").unwrap();
        let corrupt_copy = dir.path().join("corrupt_copy.parquet");
        fs::write(&corrupt_copy, b"PAR1truncated_fold_source").unwrap();
        let res = folds.fold_all(&[(file.clone(), corrupt_copy.to_string_lossy().into_owned())]);
        assert!(matches!(res, Err(Error::Query(_))), "got {res:?}");
        assert!(folds.manifest(Span::day(&file)).is_none());
        assert!(folds.manifest(Span::quarter(&file)).is_none());
        if let Ok(entries) = fs::read_dir(&folds.root) {
            for entry in entries {
                let name = entry.unwrap().file_name().to_string_lossy().into_owned();
                assert!(
                    !name.ends_with(".tmp") && !name.ends_with(".json"),
                    "unexpected leftover artifact after failed fold: {name}"
                );
            }
        }

        // Corrupt manifest JSON and path-traversal manifest targets are ignored safely in plan().
        fs::create_dir_all(&folds.root).unwrap();
        let day = Span::day(&file);
        fs::write(folds.manifest_path(day), b"{corrupt json").unwrap();
        assert!(folds.manifest(day).is_none());

        let evil = Manifest {
            file: "../escape.parquet".into(),
            sources: vec![Source {
                name: file.to_string(),
                first_issue: None,
                last_issue: None,
            }],
        };
        fs::write(folds.manifest_path(day), serde_json::to_vec(&evil).unwrap()).unwrap();
        assert!(folds.manifest(day).is_none());

        let t0 = time::macros::datetime!(2026-10-08 00:00 UTC);
        let t1 = time::macros::datetime!(2026-10-08 23:59 UTC);
        let plan = folds.plan(vec![file.to_string()], (t0, t1));
        assert!(plan.folds.is_empty());
        assert_eq!(plan.files, vec![file.to_string()]);
    }

    #[test]
    fn source_outside_fold_all_extension_and_prune_boundaries() {
        assert_eq!(RETIRED, Duration::from_secs(600));

        let t0 = time::macros::datetime!(2026-10-08 00:00 UTC);
        let t1 = time::macros::datetime!(2026-10-08 02:00 UTC);
        let t2 = time::macros::datetime!(2026-10-08 04:00 UTC);
        let t3 = time::macros::datetime!(2026-10-08 06:00 UTC);
        let src = Source {
            name: "f".into(),
            first_issue: Some(t1),
            last_issue: Some(t2),
        };
        assert!(!src.outside((t2, t3)));
        assert!(!src.outside((t0, t1)));
        assert!(src.outside((t2 + time::Duration::SECOND, t3)));
        assert!(src.outside((t0, t1 - time::Duration::SECOND)));

        // Build two tiny valid derived copies and fold them.
        let dir = tempfile::tempdir().unwrap();
        let derived_dir = dir.path().join("derived");
        let derived = super::super::derived::DerivedForecasts::new(&derived_dir);
        let folds = Folds::new(&derived_dir);
        let conn = open_connection().unwrap();

        let make_copy = |name: &str, issued: &str| {
            let file = ParquetFileName::parse(name).unwrap();
            let raw = dir.path().join(name);
            conn.execute_batch(&format!(
                "COPY (SELECT 'KDEN' AS station_id, '2026-10-08T00:00:00Z' AS begin_time,
                              '2026-10-08T12:00:00Z' AS end_time, '{issued}' AS generated_at)
                 TO '{}' (FORMAT PARQUET)",
                raw.display()
            ))
            .unwrap();
            assert_eq!(
                derived.copy(&file, &raw.to_string_lossy()).unwrap(),
                super::super::derived::Copied::Made
            );
            let copy = derived.existing(&file).unwrap();
            (file, copy)
        };

        let (file1, copy1) = make_copy(
            "forecasts_2026-10-08T01:00:00Z.parquet",
            "2026-10-08T00:30:00Z",
        );
        let (file2, copy2) = make_copy(
            "forecasts_2026-10-08T02:00:00Z.parquet",
            "2026-10-08T01:30:00Z",
        );

        assert_eq!(
            folds.fold_all(&[(file1.clone(), copy1.clone())]).unwrap(),
            2
        );
        assert_eq!(folds.fold_all(&[(file1.clone(), copy1)]).unwrap(), 0);

        // Extending an existing day fold uses only added paths + previous fold and touches old mtime.
        let day_span = Span::day(&file1);
        let prev_manifest = folds.manifest(day_span).unwrap();
        let prev_path = folds.root.join(&prev_manifest.file);
        fs::File::open(&prev_path)
            .and_then(|f| f.set_modified(SystemTime::now() - Duration::from_secs(3600)))
            .unwrap();

        assert!(
            folds
                .fold(
                    day_span,
                    vec![
                        (file1.to_string(), "/nonexistent/copy1.parquet".into()),
                        (file2.to_string(), copy2),
                    ]
                )
                .unwrap()
        );
        let prev_age = fs::metadata(&prev_path)
            .and_then(|m| m.modified())
            .unwrap()
            .elapsed()
            .unwrap();
        assert!(prev_age < Duration::from_secs(60));

        // Prune boundary tests.
        let prune_dir = tempfile::tempdir().unwrap();
        let prune_folds = Folds::new(&prune_dir.path().join("derived"));
        fs::create_dir_all(&prune_folds.root).unwrap();
        let set_age = |path: &Path, by: Duration| {
            fs::File::open(path)
                .and_then(|f| f.set_modified(SystemTime::now() - by))
                .unwrap();
        };
        let write_manifest = |name: &str, target: &str| {
            let m = Manifest {
                file: target.into(),
                sources: vec![],
            };
            fs::write(prune_folds.root.join(name), serde_json::to_vec(&m).unwrap()).unwrap();
        };

        let hidden_json = prune_folds.root.join(".hidden.json");
        fs::write(&hidden_json, b"{}").unwrap();
        write_manifest("2026-10-07.json", "2026-10-07-old.parquet");
        write_manifest("2026-10-08.json", "2026-10-08-cur.parquet");
        write_manifest("2026-10-09.json", "2026-10-09-cur.parquet");

        let old_day_pq = prune_folds.root.join("2026-10-07-old.parquet");
        let cur_pq = prune_folds.root.join("2026-10-08-cur.parquet");
        let ret_fresh = prune_folds.root.join("2026-10-08-retfresh.parquet");
        let ret_old = prune_folds.root.join("2026-10-08-retold.parquet");
        let keep_note = prune_folds.root.join("keep_old.note");
        let fresh_tmp = prune_folds.root.join(".fresh.tmp");
        let old_tmp = prune_folds.root.join(".old.tmp");
        for f in [
            &old_day_pq,
            &cur_pq,
            &ret_fresh,
            &ret_old,
            &keep_note,
            &fresh_tmp,
            &old_tmp,
        ] {
            fs::write(f, b"x").unwrap();
        }
        set_age(&cur_pq, Duration::from_secs(7200));
        set_age(&ret_fresh, Duration::from_secs(300));
        set_age(&ret_old, Duration::from_secs(1200));
        set_age(&keep_note, Duration::from_secs(7200));
        set_age(&fresh_tmp, Duration::from_secs(1800));
        set_age(&old_tmp, Duration::from_secs(7200));

        prune_folds
            .prune(time::macros::date!(2026 - 10 - 08))
            .unwrap();

        assert!(hidden_json.exists());
        assert!(!prune_folds.root.join("2026-10-07.json").exists());
        assert!(prune_folds.root.join("2026-10-08.json").exists());
        assert!(prune_folds.root.join("2026-10-09.json").exists());
        assert!(!old_day_pq.exists());
        assert!(cur_pq.exists());
        assert!(ret_fresh.exists());
        assert!(!ret_old.exists());
        assert!(keep_note.exists());
        assert!(fresh_tmp.exists());
        assert!(!old_tmp.exists());
    }
}
