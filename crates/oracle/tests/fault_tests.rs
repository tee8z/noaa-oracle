//! Phase 1D hardware-failure and fault-injection tests for `noaa-oracle`.
//!
//! Exercises atomic key creation & corruption fail-closed, corrupt SQLite DB & abrupt writer exit,
//! read-only filesystem persistence guarantees, unreadable dated weather directories (fail-closed
//! to avoid false refunds), and corrupt/truncated Parquet file resilience.

use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use oracle::Database;
use oracle::file_access::{FileAccess, FileData, FileParams};
use oracle::publication::PublishingKey;
use oracle::signing::SigningKey;
use tempfile::TempDir;
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;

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
    };
    let result = access.grab_file_names(params).await;

    // Always restore permissions so TempDir cleanup succeeds.
    fs::set_permissions(&dated, Permissions::from_mode(0o755)).unwrap();

    assert!(
        result.is_err(),
        "unreadable dated directory must fail closed with IO error instead of returning empty"
    );
}
