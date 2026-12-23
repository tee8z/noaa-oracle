//! Phase 1D hardware-failure and fault-injection tests for `noaa-oracle`.
//!
//! Exercises atomic key creation & corruption fail-closed, corrupt SQLite DB & abrupt writer exit,
//! read-only filesystem persistence guarantees, unreadable dated weather directories (fail-closed
//! to avoid false refunds), and corrupt/truncated Parquet file resilience.

use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::Duration;

use async_trait::async_trait;
use nostr::key::Keys;
use oracle::Database;
use oracle::events::{AddEventEntry, CreateEvent, ValueOptions, WeatherChoices};
use oracle::file_access::{FileAccess, FileData, FileParams};
use oracle::oracle::{Clock, Error as OracleError, Oracle};
use oracle::publication::PublishingKey;
use oracle::signing::SigningKey;
use oracle::sources::{
    Metric, ObservationWindow, OutcomeSource, ParRule, Reading, SourceError, SourceId, Sources,
};
use tempfile::TempDir;
use time::{OffsetDateTime, macros::datetime};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[test]
fn signing_and_publishing_keys_publish_atomically_and_fail_closed_on_faults() {
    let dir = TempDir::new().unwrap();
    let sign_path = dir.path().join("oracle.pem");
    let pub_path = dir.path().join("publishing.pem");

    let created = SigningKey::load_or_create(&sign_path).unwrap();
    let reloaded = SigningKey::load_or_create(&sign_path).unwrap();
    assert_eq!(created.public_key(), reloaded.public_key());

    let pub_created = PublishingKey::load_or_create(&pub_path).unwrap();
    let pub_reloaded = PublishingKey::load_or_create(&pub_path).unwrap();
    assert_eq!(pub_created.public_key(), pub_reloaded.public_key());

    for path in [&sign_path, &pub_path] {
        let mode = fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "key files must be mode 0600");
    }
    let names: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names.len(), 2, "no temporary key files left behind");

    // Read-only directory fails cleanly without leaving a partial key file.
    let ro_dir = dir.path().join("readonly");
    fs::create_dir(&ro_dir).unwrap();
    fs::set_permissions(&ro_dir, Permissions::from_mode(0o555)).unwrap();
    let ro_key = ro_dir.join("oracle.pem");
    let res = SigningKey::load_or_create(&ro_key);
    fs::set_permissions(&ro_dir, Permissions::from_mode(0o755)).unwrap();
    assert!(res.is_err());
    assert!(
        !ro_key.exists(),
        "failed creation must leave no partial key"
    );

    // Empty, truncated, and world-readable key files must fail closed.
    let empty = dir.path().join("empty.pem");
    fs::write(&empty, b"").unwrap();
    fs::set_permissions(&empty, Permissions::from_mode(0o600)).unwrap();
    assert!(SigningKey::load_or_create(&empty).is_err());

    let truncated = dir.path().join("truncated.pem");
    fs::write(&truncated, b"-----BEGIN EC PRIVATE KEY-----\nAAAA").unwrap();
    fs::set_permissions(&truncated, Permissions::from_mode(0o600)).unwrap();
    assert!(SigningKey::load_or_create(&truncated).is_err());

    fs::set_permissions(&sign_path, Permissions::from_mode(0o644)).unwrap();
    let perm_res = SigningKey::load_or_create(&sign_path);
    fs::set_permissions(&sign_path, Permissions::from_mode(0o600)).unwrap();
    assert!(perm_res.is_err(), "0644 key file must be refused");
}

#[tokio::test]
async fn corrupt_sqlite_database_fails_closed_without_wiping_file() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join(oracle::database::DATABASE_FILE);
    let garbage = b"corrupted oracle sqlite bytes!";
    fs::write(&db_path, garbage).unwrap();

    assert!(
        Database::open(dir.path()).await.is_err(),
        "corrupt events.sqlite must fail closed on open"
    );
    assert_eq!(
        fs::read(&db_path).unwrap(),
        garbage,
        "failed open must never overwrite corrupt database"
    );
}

#[tokio::test]
async fn abrupt_writer_exit_fails_writes_and_preserves_committed_oracle_key() {
    let dir = TempDir::new().unwrap();
    let key = SigningKey::load_or_create(&dir.path().join("oracle.pem")).unwrap();

    let (db, writer) = Database::open(dir.path()).await.unwrap();
    let shutdown = CancellationToken::new();
    let writer_handle = tokio::spawn(writer.run(shutdown.clone()));

    db.add_oracle_metadata(key.x_only_public_key())
        .await
        .unwrap();
    assert_eq!(
        db.get_stored_public_key().await.unwrap(),
        Some(key.x_only_public_key())
    );
    assert!(db.is_ready().await);

    // Abruptly abort the writer task to simulate crash/unexpected writer exit.
    writer_handle.abort();
    tokio::time::sleep(Duration::from_millis(50)).await;

    assert!(!db.is_writer_available());
    assert!(
        db.take_lease("etl", "node-1", Duration::from_secs(30))
            .await
            .is_err(),
        "writes must fail once sole writer exits"
    );
    drop(db);

    // Reopening recovers the committed oracle public key lock intact.
    let (reopened, writer) = Database::open(dir.path()).await.unwrap();
    let shutdown = CancellationToken::new();
    let handle = tokio::spawn(writer.run(shutdown.clone()));
    assert_eq!(
        reopened.get_stored_public_key().await.unwrap(),
        Some(key.x_only_public_key())
    );
    reopened.stop_readiness();
    shutdown.cancel();
    handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn unreadable_dated_weather_directory_fails_closed() {
    let dir = TempDir::new().unwrap();
    let dated = dir.path().join("2030-01-01");
    fs::create_dir_all(&dated).unwrap();
    fs::write(
        dated.join("observations_2030-01-01T12:00:00Z.parquet"),
        b"PAR1stubPAR1",
    )
    .unwrap();

    // Remove all read/execute permissions from the dated directory.
    fs::set_permissions(&dated, Permissions::from_mode(0o000)).unwrap();

    let access = FileAccess::new(dir.path().to_string_lossy().into_owned());
    let params = FileParams {
        start: Some(
            OffsetDateTime::parse(
                "2030-01-01T00:00:00Z",
                &time::format_description::well_known::Rfc3339,
            )
            .unwrap(),
        ),
        end: Some(
            OffsetDateTime::parse(
                "2030-01-01T23:59:59Z",
                &time::format_description::well_known::Rfc3339,
            )
            .unwrap(),
        ),
        observations: Some(true),
        forecasts: Some(false),
        storms: None,
    };
    let result = access.grab_file_names(params).await;

    // Always restore permissions so TempDir cleanup succeeds.
    fs::set_permissions(&dated, Permissions::from_mode(0o755)).unwrap();

    assert!(
        result.is_err(),
        "unreadable dated directory must fail closed with IO error instead of returning empty"
    );
}

const TEST_METRICS: &[Metric] = &[Metric {
    id: "temp_high",
    par: ParRule::Exact,
    calibrated: false,
}];

struct FaultSource {
    fail_reads: AtomicBool,
    calls: AtomicUsize,
    cancel_on_first_settlement: Mutex<Option<CancellationToken>>,
}

impl FaultSource {
    fn new(fail_reads: bool) -> Arc<Self> {
        Arc::new(Self {
            fail_reads: AtomicBool::new(fail_reads),
            calls: AtomicUsize::new(0),
            cancel_on_first_settlement: Mutex::new(None),
        })
    }

    fn cancel_after_first_settlement(&self, token: CancellationToken) {
        *self.cancel_on_first_settlement.lock().unwrap() = Some(token);
    }
}

#[async_trait]
impl OutcomeSource for FaultSource {
    fn id(&self) -> SourceId {
        SourceId::new("noaa_weather")
    }

    fn metrics(&self) -> &'static [Metric] {
        TEST_METRICS
    }

    fn validate_target(&self, _target: &str) -> Result<(), SourceError> {
        Ok(())
    }

    async fn readings(
        &self,
        _window: ObservationWindow,
        targets: &[String],
    ) -> Result<Vec<Reading>, SourceError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_reads.load(Ordering::SeqCst) {
            return Err(SourceError::Unavailable(Box::new(std::io::Error::other(
                "injected source fault",
            ))));
        }
        Ok(targets
            .iter()
            .map(|target| Reading {
                target: target.clone(),
                metric: "temp_high".into(),
                baseline: Some(70.0),
                observed: Some(75.0),
            })
            .collect())
    }

    async fn settlement_readings(
        &self,
        window: ObservationWindow,
        targets: &[String],
        _required_collected_after: OffsetDateTime,
        _metrics: &[String],
    ) -> Result<Vec<Reading>, SourceError> {
        if let Some(token) = self.cancel_on_first_settlement.lock().unwrap().take() {
            token.cancel();
        }
        self.readings(window, targets).await
    }
}

fn adjustable_clock(initial: OffsetDateTime) -> (Arc<Mutex<OffsetDateTime>>, Clock) {
    let shared = Arc::new(Mutex::new(initial));
    let reader = Arc::clone(&shared);
    let clock: Clock = Arc::new(move || *reader.lock().unwrap());
    (shared, clock)
}

fn sample_event(start: OffsetDateTime) -> CreateEvent {
    CreateEvent {
        id: Uuid::now_v7(),
        signing_date: start + time::Duration::hours(26),
        start_observation_date: start,
        end_observation_date: start + time::Duration::hours(24),
        source: None,
        locations: vec!["KORD".into()],
        number_of_values_per_entry: 1,
        total_allowed_entries: 2,
        number_of_places_win: 1,
        scoring_fields: Some(vec!["temp_high".into()]),
        unlisted: false,
        scoring_rules: None,
        lines_from_event: None,
        streak: None,
    }
}

fn sample_entries(event_id: Uuid) -> Vec<AddEventEntry> {
    [ValueOptions::Over, ValueOptions::Under]
        .into_iter()
        .map(|choice| AddEventEntry {
            id: Uuid::now_v7(),
            event_id,
            picks: vec![],
            expected_observations: vec![WeatherChoices {
                stations: "KORD".into(),
                temp_high: Some(choice),
                ..Default::default()
            }],
            captain: None,
        })
        .collect()
}

#[tokio::test]
async fn oracle_new_rejects_key_mismatch() {
    let dir = TempDir::new().unwrap();
    let (db, writer) = Database::open(dir.path()).await.unwrap();
    let shutdown = CancellationToken::new();
    let writer_handle = tokio::spawn(writer.run(shutdown.clone()));

    let source = FaultSource::new(false);
    let sources = Sources::new(source, []);
    let (_, clock) = adjustable_clock(datetime!(2030-06-01 00:00 UTC));

    let key_a = dir.path().join("oracle_a.pem");
    let key_b = dir.path().join("oracle_b.pem");
    let _first = Oracle::new(db.clone(), sources.clone(), &key_a, clock.clone())
        .await
        .expect("first oracle should lock database to key_a");

    let mismatch = Oracle::new(db.clone(), sources, &key_b, clock).await;
    assert!(
        matches!(mismatch, Err(OracleError::KeyMismatch { .. })),
        "opening database with a different signing key must fail closed"
    );

    db.stop_readiness();
    shutdown.cancel();
    writer_handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn repeat_etl_data_after_attestation_is_idempotent() {
    let dir = TempDir::new().unwrap();
    let (db, writer) = Database::open(dir.path()).await.unwrap();
    let shutdown = CancellationToken::new();
    let writer_handle = tokio::spawn(writer.run(shutdown.clone()));

    let start = datetime!(2030-06-01 00:00 UTC);
    let (now, clock) = adjustable_clock(start - time::Duration::hours(2));
    let source = FaultSource::new(false);
    let oracle = Oracle::new(
        db.clone(),
        Sources::new(source.clone(), []),
        &dir.path().join("oracle.pem"),
        clock,
    )
    .await
    .unwrap();

    let coordinator = Keys::generate().public_key();
    let created = oracle
        .create_event(coordinator, sample_event(start))
        .await
        .unwrap();
    oracle
        .add_event_entries(coordinator, created.id, sample_entries(created.id))
        .await
        .unwrap();

    *now.lock().unwrap() = created.signing_date + time::Duration::minutes(1);
    let first = oracle.etl_data(1).await.unwrap();
    assert_eq!(first.attested, 1);
    assert_eq!(first.failed, 0);

    let attested = oracle.get_event(created.id).await.unwrap();
    assert!(attested.attestation.is_some());
    let calls_after_first = source.calls.load(Ordering::SeqCst);

    let second = oracle.etl_data(2).await.unwrap();
    assert_eq!(second.attested, 0);
    assert_eq!(second.refreshed, 0);
    assert_eq!(second.failed, 0);
    assert_eq!(
        source.calls.load(Ordering::SeqCst),
        calls_after_first,
        "attested event must not be re-read on subsequent ETL passes"
    );
    let reloaded = oracle.get_event(created.id).await.unwrap();
    assert_eq!(reloaded.attestation, attested.attestation);

    db.stop_readiness();
    shutdown.cancel();
    writer_handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn etl_data_until_respects_cancellation_token() {
    let dir = TempDir::new().unwrap();
    let (db, writer) = Database::open(dir.path()).await.unwrap();
    let shutdown = CancellationToken::new();
    let writer_handle = tokio::spawn(writer.run(shutdown.clone()));

    let start = datetime!(2030-06-01 00:00 UTC);
    let (now, clock) = adjustable_clock(start - time::Duration::hours(2));
    let source = FaultSource::new(false);
    let oracle = Oracle::new(
        db.clone(),
        Sources::new(source.clone(), []),
        &dir.path().join("oracle.pem"),
        clock,
    )
    .await
    .unwrap();

    let coordinator = Keys::generate().public_key();
    let ev1 = oracle
        .create_event(coordinator, sample_event(start))
        .await
        .unwrap();
    let ev2 = oracle
        .create_event(coordinator, sample_event(start))
        .await
        .unwrap();
    oracle
        .add_event_entries(coordinator, ev1.id, sample_entries(ev1.id))
        .await
        .unwrap();
    oracle
        .add_event_entries(coordinator, ev2.id, sample_entries(ev2.id))
        .await
        .unwrap();

    *now.lock().unwrap() = ev1.signing_date + time::Duration::minutes(1);

    // Pre-cancelled token exits before touching any event.
    let pre_cancelled = CancellationToken::new();
    pre_cancelled.cancel();
    let skipped = oracle.etl_data_until(1, &pre_cancelled).await.unwrap();
    assert_eq!(skipped.attested, 0);
    assert_eq!(skipped.refreshed, 0);
    assert_eq!(source.calls.load(Ordering::SeqCst), 0);

    // Mid-pass cancellation stops after the first event and leaves the second for the next pass.
    let mid_stop = CancellationToken::new();
    source.cancel_after_first_settlement(mid_stop.clone());
    let partial = oracle.etl_data_until(2, &mid_stop).await.unwrap();
    assert_eq!(partial.attested, 1);

    let remainder = oracle.etl_data(3).await.unwrap();
    assert_eq!(remainder.attested, 1);
    assert!(
        oracle
            .get_event(ev1.id)
            .await
            .unwrap()
            .attestation
            .is_some()
    );
    assert!(
        oracle
            .get_event(ev2.id)
            .await
            .unwrap()
            .attestation
            .is_some()
    );

    db.stop_readiness();
    shutdown.cancel();
    writer_handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn settle_without_entries_succeeds_even_when_outcome_source_fails() {
    let dir = TempDir::new().unwrap();
    let (db, writer) = Database::open(dir.path()).await.unwrap();
    let shutdown = CancellationToken::new();
    let writer_handle = tokio::spawn(writer.run(shutdown.clone()));

    let start = datetime!(2030-06-01 00:00 UTC);
    let (now, clock) = adjustable_clock(start - time::Duration::hours(2));
    let source = FaultSource::new(true);
    let oracle = Oracle::new(
        db.clone(),
        Sources::new(source, []),
        &dir.path().join("oracle.pem"),
        clock,
    )
    .await
    .unwrap();

    let coordinator = Keys::generate().public_key();
    let created = oracle
        .create_event(coordinator, sample_event(start))
        .await
        .unwrap();

    *now.lock().unwrap() = created.signing_date + time::Duration::minutes(1);
    let summary = oracle.etl_data(1).await.unwrap();
    assert_eq!(summary.settled_without_entries, 1);
    assert_eq!(summary.failed, 0);
    assert_eq!(summary.attested, 0);

    let settled = oracle.get_event(created.id).await.unwrap();
    assert!(settled.settled_without_entries_at.is_some());
    assert!(settled.attestation.is_none());

    // Subsequent pass leaves the closed event alone.
    let second = oracle.etl_data(2).await.unwrap();
    assert_eq!(second.settled_without_entries, 0);
    assert_eq!(second.refreshed, 0);
    assert_eq!(second.failed, 0);

    db.stop_readiness();
    shutdown.cancel();
    writer_handle.await.unwrap().unwrap();
}
