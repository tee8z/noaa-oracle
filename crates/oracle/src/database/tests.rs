use super::*;
use crate::{
    events::{EXPIRY_AFTER_SIGNING, EventStatus, ValueOptions},
    scoring::Pick,
    signing::SigningKey,
};
use futures::poll;
use std::{future::Future, sync::atomic::Ordering};
use time::Duration as TimeDuration;
use tokio::{sync::oneshot, task::JoinHandle};
use tokio_util::sync::CancellationToken;

const TEST_TIMEOUT: Duration = Duration::from_secs(5);

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(TEST_TIMEOUT, future)
        .await
        .expect("database test timed out")
}

fn start(writer: DatabaseWriter) -> (CancellationToken, JoinHandle<Result<()>>) {
    let shutdown = CancellationToken::new();
    (shutdown.clone(), tokio::spawn(writer.run(shutdown)))
}

async fn open(capacity: usize) -> (tempfile::TempDir, Database, DatabaseWriter) {
    let directory = tempfile::tempdir().unwrap();
    let (database, writer) = bounded(Database::open_with_capacity(directory.path(), capacity))
        .await
        .unwrap();
    (directory, database, writer)
}

/// A stored-shape event; the announcement content does not matter here.
fn create_event_data(entries: usize) -> NewEvent {
    let directory = tempfile::tempdir().unwrap();
    let key = SigningKey::load_or_create(&directory.path().join("oracle.pem")).unwrap();
    let id = Uuid::now_v7();
    let start = (OffsetDateTime::now_utc() + TimeDuration::hours(1))
        .replace_nanosecond(0)
        .unwrap();
    NewEvent {
        id,
        source: "noaa_weather".into(),
        signing_date: start + TimeDuration::hours(3),
        start_observation_date: start,
        end_observation_date: start + TimeDuration::hours(1),
        locations: vec!["KORD".into(), "KSAW".into()],
        metrics: vec!["temp_high".into(), "wind_speed".into()],
        number_of_values_per_entry: 3,
        total_allowed_entries: entries.max(2),
        number_of_places_win: 1,
        nonce: key.new_event_nonce(id),
        event_announcement: EventLockingConditions {
            locking_points: vec![],
            expiry: Some(1),
        },
        coordinator_pubkey: "npub1coordinator".into(),
        unlisted: false,
        scoring_rules: crate::scoring::ScoringRules::Fixed,
        lines: vec![],
        streak: None,
        rounds: vec![],
    }
}

async fn add(database: &Database, entries: usize) -> NewEvent {
    let event = create_event_data(entries);
    bounded(database.add_event(&event)).await.unwrap();
    event
}

fn entry(event_id: Uuid, station: &str) -> Entry {
    Entry {
        id: Uuid::now_v7(),
        event_id,
        picks: vec![
            Pick {
                target: station.into(),
                metric: "temp_high".into(),
                prediction: ValueOptions::Over,
                captain: false,
            },
            Pick {
                target: station.into(),
                metric: "wind_speed".into(),
                prediction: ValueOptions::Par,
                captain: false,
            },
        ],
        score: None,
        base_score: None,
    }
}

async fn event_count(database: &Database) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM events")
        .fetch_one(database.db.readers())
        .await
        .unwrap()
}

/// Holds a real SQLite write lock until released, confined to the temporary
/// test database. The returned receiver fires once the lock is held.
async fn hold_write(
    database: &Database,
) -> (oneshot::Sender<()>, JoinHandle<Result<(), WriteError>>) {
    let (started, entered) = oneshot::channel();
    let (release, released) = oneshot::channel();
    let database = database.clone();
    let caller = tokio::spawn(async move {
        database
            .db
            .write(move |connection, _| {
                Box::pin(async move {
                    sqlx::query("INSERT INTO oracle_metadata (pubkey, name) VALUES (?, ?)")
                        .bind(vec![1u8; 32])
                        .bind("held")
                        .execute(&mut *connection)
                        .await?;
                    let _ = started.send(());
                    let _ = released.await;
                    Ok(())
                })
            })
            .await
    });
    bounded(entered).await.unwrap();
    (release, caller)
}

#[tokio::test]
async fn zero_capacity_is_rejected_before_creating_a_database() {
    let directory = tempfile::tempdir().unwrap();
    assert!(
        Database::open_with_capacity(directory.path(), 0)
            .await
            .is_err()
    );
    assert!(!directory.path().join(DATABASE_FILE).exists());
}

#[tokio::test]
async fn writes_reply_only_after_commit_and_clones_share_the_writer() {
    let (_directory, database, writer) = open(1).await;
    let (shutdown, task) = start(writer);
    let (release, holder) = hold_write(&database).await;
    let event = create_event_data(2);
    let event_id = event.id;
    let clone = database.clone();
    let inserted = event.clone();
    let mut pending = Box::pin(async move { clone.add_event(&inserted).await });
    assert!(poll!(pending.as_mut()).is_pending());
    assert_eq!(event_count(&database).await, 0, "reply preceded commit");
    assert!(
        matches!(
            database.add_event(&create_event_data(2)).await,
            Err(WriteError::Unavailable)
        ),
        "clones must share one queue"
    );

    release.send(()).unwrap();
    bounded(holder).await.unwrap().unwrap();
    bounded(pending).await.unwrap();
    assert_eq!(event_count(&database).await, 1);
    let stored = bounded(database.get_event(event_id))
        .await
        .unwrap()
        .expect("event exists");
    assert_eq!(stored.nonce, event.nonce);
    assert_eq!(stored.locations, event.locations);
    assert_eq!(stored.metrics, event.metrics);
    assert_eq!(stored.signing_date, event.signing_date);
    assert_eq!(
        stored.status(event.start_observation_date),
        EventStatus::Running
    );
    assert_eq!(stored.total_entries, 0);
    assert_eq!(
        database.event_announcement(event_id).await.unwrap(),
        Some(event.event_announcement.clone())
    );
    assert!(database.is_ready().await);

    shutdown.cancel();
    bounded(task).await.unwrap().unwrap();
    assert!(!database.is_writer_available());
}

/// Admit a command, then finish its caller before receiving the commit reply.
async fn admit_without_waiting(database: &Database, event: &NewEvent) {
    let mut pending = Box::pin(database.add_event(event));
    assert!(poll!(pending.as_mut()).is_pending());
}

async fn close_test_database(database: Database) {
    database.db.readers().close().await;
}

#[tokio::test]
async fn full_queue_rejects_before_admission_and_shutdown_drains_dropped_replies() {
    let (directory, database, writer) = open(2).await;
    let migrations: Vec<(i64, bool)> =
        sqlx::query_as("SELECT version, success FROM _sqlx_migrations ORDER BY version")
            .fetch_all(database.db.readers())
            .await
            .unwrap();
    assert!(!migrations.is_empty());
    let (shutdown, task) = start(writer);
    let (release, holder) = hold_write(&database).await;
    let first = create_event_data(2);
    let first_id = first.id;
    admit_without_waiting(&database, &first).await;
    let second = create_event_data(2);
    let second_id = second.id;
    let mut retained = Box::pin(database.add_event(&second));
    assert!(poll!(retained.as_mut()).is_pending());
    assert!(matches!(
        database.add_event(&create_event_data(2)).await,
        Err(WriteError::Unavailable)
    ));
    shutdown.cancel();
    release.send(()).unwrap();
    bounded(holder).await.unwrap().unwrap();
    bounded(retained).await.unwrap();
    bounded(task).await.unwrap().unwrap();
    assert!(!database.is_ready().await);
    assert!(matches!(
        database.add_event(&create_event_data(2)).await,
        Err(WriteError::Unavailable)
    ));

    // Reopening preserves admitted commits and applied migrations.
    let (reopened, writer) = bounded(Database::open(directory.path())).await.unwrap();
    assert_eq!(event_count(&reopened).await, 2);
    assert!(reopened.get_event(first_id).await.unwrap().is_some());
    assert!(reopened.get_event(second_id).await.unwrap().is_some());
    let reopened_migrations: Vec<(i64, bool)> =
        sqlx::query_as("SELECT version, success FROM _sqlx_migrations ORDER BY version")
            .fetch_all(reopened.db.readers())
            .await
            .unwrap();
    assert_eq!(reopened_migrations, migrations);
    let (shutdown, task) = start(writer);
    shutdown.cancel();
    bounded(task).await.unwrap().unwrap();
}

#[tokio::test]
async fn waiting_writes_queue_behind_capacity_instead_of_failing() {
    let (_directory, database, writer) = open(1).await;
    let (shutdown, task) = start(writer);
    let event = add(&database, 2).await;
    let (release, holder) = hold_write(&database).await;
    let queued_event = create_event_data(2);
    let mut queued = Box::pin(database.add_event(&queued_event));
    assert!(poll!(queued.as_mut()).is_pending());
    assert!(matches!(
        database.add_event(&create_event_data(2)).await,
        Err(WriteError::Unavailable)
    ));
    let mut waiting = Box::pin(database.record_attestation(event.id, MaybeScalar::Zero));
    assert!(poll!(waiting.as_mut()).is_pending());

    release.send(()).unwrap();
    bounded(holder).await.unwrap().unwrap();
    bounded(queued).await.unwrap();
    assert!(bounded(waiting).await.unwrap());
    let signed = database.get_event(event.id).await.unwrap().unwrap();
    assert_eq!(signed.attestation, Some(MaybeScalar::Zero));
    let unattested = database
        .events_to_settle(OffsetDateTime::now_utc())
        .await
        .unwrap();
    assert!(unattested.iter().all(|active| active.id != event.id));
    assert_eq!(unattested.len(), 1, "the queued event is still unattested");
    shutdown.cancel();
    bounded(task).await.unwrap().unwrap();
}

#[tokio::test]
async fn waiting_write_fails_unavailable_once_writer_closes() {
    let (_directory, database, writer) = open(1).await;
    let (shutdown, task) = start(writer);
    let event = add(&database, 2).await;
    let (release, holder) = hold_write(&database).await;
    let queued_event = create_event_data(2);
    let mut queued = Box::pin(database.add_event(&queued_event));
    assert!(poll!(queued.as_mut()).is_pending());

    let mut waiting = Box::pin(database.record_attestation(event.id, MaybeScalar::Zero));
    assert!(poll!(waiting.as_mut()).is_pending());

    shutdown.cancel();
    release.send(()).unwrap();
    bounded(holder).await.unwrap().unwrap();
    bounded(queued).await.unwrap();
    assert!(matches!(
        bounded(waiting).await,
        Err(WriteError::Unavailable)
    ));
    bounded(task).await.unwrap().unwrap();
}

#[tokio::test]
async fn an_attestation_is_never_replaced() {
    let (_directory, database, writer) = open(8).await;
    let (shutdown, task) = start(writer);
    let event = add(&database, 2).await;
    let first = MaybeScalar::from_slice(&[7; 32]).unwrap();
    assert!(
        bounded(database.record_attestation(event.id, first))
            .await
            .unwrap()
    );
    assert!(
        !bounded(database.record_attestation(event.id, MaybeScalar::Zero))
            .await
            .unwrap()
    );
    let stored = database.get_event(event.id).await.unwrap().unwrap();
    assert_eq!(stored.attestation, Some(first));
    shutdown.cancel();
    bounded(task).await.unwrap().unwrap();
}

#[tokio::test]
async fn entries_readings_and_scores_round_trip() {
    let (_directory, database, writer) = open(8).await;
    let (shutdown, task) = start(writer);
    let event = add(&database, 2).await;
    let first = entry(event.id, "KORD");
    let second = entry(event.id, "KSAW");
    let (first, second) = if first.id < second.id {
        (first, second)
    } else {
        (second, first)
    };
    assert!(
        bounded(database.add_event_entries(event.id, vec![first.clone(), second.clone()]))
            .await
            .unwrap()
    );
    assert!(
        !bounded(database.add_event_entries(event.id, vec![entry(event.id, "KORD")]))
            .await
            .unwrap(),
        "a second submission writes nothing"
    );

    let entries = database.event_entries(event.id).await.unwrap();
    assert_eq!(entries, vec![first.clone(), second.clone()]);
    assert_eq!(
        database.event_entry(event.id, second.id).await.unwrap(),
        Some(second.clone())
    );
    assert!(
        database
            .event_entry(event.id, Uuid::now_v7())
            .await
            .unwrap()
            .is_none()
    );

    let reading = |target: &str, metric: &str, observed| Reading {
        target: target.into(),
        metric: metric.into(),
        baseline: Some(60.0),
        observed,
    };
    let readings = vec![
        reading("KORD", "temp_high", Some(61.5)),
        reading("KSAW", "temp_high", None),
    ];
    bounded(database.replace_readings(event.id, readings.clone()))
        .await
        .unwrap();
    bounded(database.replace_readings(event.id, readings.clone()))
        .await
        .unwrap();
    assert_eq!(
        database
            .readings(&[event.id])
            .await
            .unwrap()
            .remove(&event.id),
        Some(readings),
        "replacing readings does not accumulate rows"
    );

    bounded(database.update_entry_scores(vec![
        EntryScore {
            id: first.id,
            total_score: 20_000,
            base_score: 20,
        },
        EntryScore {
            id: second.id,
            total_score: 10_000,
            base_score: 0,
        },
    ]))
    .await
    .unwrap();
    let scored = database.event_entries(event.id).await.unwrap();
    assert_eq!(scored[0].score, Some(20_000));
    assert_eq!(scored[0].base_score, Some(20));
    assert_eq!(
        scored[1].base_score,
        Some(0),
        "a zero score is still a score"
    );

    let listed = database.list_events(&[event.id], 10).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].total_entries, 2);
    assert_eq!(database.list_events(&[], 10).await.unwrap().len(), 1);
    shutdown.cancel();
    bounded(task).await.unwrap().unwrap();
}

#[tokio::test]
async fn readers_are_read_only_and_query_only() {
    let (_directory, database, writer) = open(8).await;
    let (shutdown, task) = start(writer);
    let mut reader = database.db.readers().acquire().await.unwrap();
    let query_only: i64 = sqlx::query_scalar("PRAGMA query_only")
        .fetch_one(&mut *reader)
        .await
        .unwrap();
    assert_eq!(query_only, 1);
    assert!(
        sqlx::query("INSERT INTO oracle_metadata (pubkey, name) VALUES (X'00', 'reader')")
            .execute(&mut *reader)
            .await
            .is_err()
    );
    sqlx::query("PRAGMA query_only=OFF")
        .execute(&mut *reader)
        .await
        .unwrap();
    assert!(
        sqlx::query("INSERT INTO oracle_metadata (pubkey, name) VALUES (X'00', 'reader')")
            .execute(&mut *reader)
            .await
            .is_err(),
        "read-only connections reject writes even without query_only"
    );
    reader.close().await.unwrap();
    shutdown.cancel();
    bounded(task).await.unwrap().unwrap();
}

#[tokio::test]
async fn oracle_metadata_is_stored_once() {
    let (_directory, database, writer) = open(8).await;
    let (shutdown, task) = start(writer);
    assert!(database.get_stored_public_key().await.unwrap().is_none());
    let key = dlctix::musig2::secp256k1::SecretKey::new(&mut rand::rng());
    let pubkey = key
        .x_only_public_key(&dlctix::musig2::secp256k1::Secp256k1::new())
        .0;
    bounded(database.add_oracle_metadata(pubkey)).await.unwrap();
    bounded(database.add_oracle_metadata(pubkey)).await.unwrap();
    assert_eq!(
        database.get_stored_public_key().await.unwrap(),
        Some(pubkey)
    );
    shutdown.cancel();
    bounded(task).await.unwrap().unwrap();
}

#[tokio::test]
async fn one_oracle_process_runs_processing_until_it_hands_over() {
    let directory = tempfile::tempdir().unwrap();
    let (blue, blue_writer) = bounded(Database::open(directory.path())).await.unwrap();
    let (green, green_writer) = bounded(Database::open(directory.path())).await.unwrap();
    let (blue_shutdown, blue_task) = start(blue_writer);
    let (green_shutdown, green_task) = start(green_writer);
    let ttl = Duration::from_secs(900);

    assert!(bounded(blue.take_lease("etl", "blue", ttl)).await.unwrap());
    assert!(
        !bounded(green.take_lease("etl", "green", ttl))
            .await
            .unwrap()
    );
    assert!(
        bounded(blue.take_lease("etl", "blue", ttl)).await.unwrap(),
        "the holder renews"
    );

    // A stopping process hands over at once.
    bounded(blue.release_lease("etl", "blue")).await.unwrap();
    assert!(
        bounded(green.take_lease("etl", "green", ttl))
            .await
            .unwrap()
    );
    assert!(!bounded(blue.take_lease("etl", "blue", ttl)).await.unwrap());

    // A holder that stops renewing loses the lease when it expires.
    bounded(green.release_lease("etl", "green")).await.unwrap();
    let short = Duration::from_millis(50);
    assert!(
        bounded(blue.take_lease("etl", "blue", short))
            .await
            .unwrap()
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        bounded(green.take_lease("etl", "green", ttl))
            .await
            .unwrap()
    );

    blue_shutdown.cancel();
    green_shutdown.cancel();
    bounded(blue_task).await.unwrap().unwrap();
    bounded(green_task).await.unwrap().unwrap();
}

/// An event with this window, relative to `now`, listed or not.
async fn add_window(
    database: &Database,
    now: OffsetDateTime,
    starts_in: TimeDuration,
    window: TimeDuration,
    unlisted: bool,
) -> Uuid {
    let mut event = create_event_data(2);
    event.start_observation_date = now + starts_in;
    event.end_observation_date = event.start_observation_date + window;
    event.signing_date = event.end_observation_date + TimeDuration::minutes(5);
    event.unlisted = unlisted;
    bounded(database.add_event(&event)).await.unwrap();
    event.id
}

#[tokio::test]
async fn the_events_list_filters_unlisted_events_and_status_before_its_limit() {
    let (_directory, database, writer) = open(8).await;
    let (shutdown, task) = start(writer);
    let now = OffsetDateTime::now_utc().replace_nanosecond(0).unwrap();
    let hours = TimeDuration::hours;
    // Oldest first: a signed listed event, a running one, then unlisted
    // events that would fill a limit applied after the query, all but one
    // with entries. Window length plays no part: a short listed event is
    // listed.
    let signed = add_window(&database, now, -hours(30), hours(24), false).await;
    assert!(
        bounded(database.record_attestation(signed, MaybeScalar::from_slice(&[7; 32]).unwrap()))
            .await
            .unwrap()
    );
    let running = add_window(&database, now, -TimeDuration::minutes(5), hours(24), false).await;
    let mut unlisted = vec![];
    for _ in 0..5 {
        unlisted.push(add_window(&database, now, -hours(30), hours(24), true).await);
    }
    for &event in &unlisted[1..] {
        assert!(
            bounded(database.add_event_entries(event, vec![entry(event, "KORD")]))
                .await
                .unwrap()
        );
    }
    let live_unlisted = add_window(&database, now, hours(1), hours(24), true).await;
    let short = add_window(&database, now, hours(1), TimeDuration::minutes(10), false).await;

    let page = |status, include_unlisted, before, limit| EventListQuery {
        status,
        include_unlisted,
        before,
        limit,
    };
    let ids = |records: Vec<EventRecord>| records.into_iter().map(|r| r.id).collect::<Vec<_>>();

    // Without unlisted events, the three listed events fit a limit of three.
    let listed = database
        .event_page(&page(None, false, None, 3), now)
        .await
        .unwrap();
    assert!(listed.iter().all(|event| !event.unlisted));
    assert_eq!(ids(listed), vec![short, running, signed]);
    let only_running = database
        .event_page(&page(Some(EventStatus::Running), false, None, 10), now)
        .await
        .unwrap();
    assert_eq!(ids(only_running), vec![running]);
    let completed_unlisted = database
        .event_page(&page(Some(EventStatus::Completed), true, None, 10), now)
        .await
        .unwrap();
    // The finished event without entries will never be signed: it is not
    // completed.
    assert_eq!(ids(completed_unlisted.clone()), {
        let mut awaiting = unlisted[1..].to_vec();
        awaiting.reverse();
        awaiting
    });
    assert!(completed_unlisted.iter().all(|event| event.unlisted));

    // Paging with unlisted events: newest first, then the page before the
    // last id.
    let first = ids(database
        .event_page(&page(None, true, None, 4), now)
        .await
        .unwrap());
    assert_eq!(first[..2], [short, live_unlisted]);
    let rest = ids(database
        .event_page(&page(None, true, first.last().copied(), 10), now)
        .await
        .unwrap());
    assert_eq!(rest.len(), 5);
    assert_eq!(rest.last(), Some(&signed));

    // Counts match the lists, and say how many unlisted events are hidden.
    let counts = database.event_counts(false, now).await.unwrap();
    assert_eq!(
        counts,
        EventCounts {
            live: 1,
            running: 1,
            completed: 0,
            without_entries: 0,
            signed: 1,
            unlisted: 6,
        }
    );
    let with_unlisted = database.event_counts(true, now).await.unwrap();
    assert_eq!(
        (
            with_unlisted.live,
            with_unlisted.completed,
            with_unlisted.without_entries
        ),
        (2, 4, 1)
    );
    assert_eq!(with_unlisted.of(None), 9);
    assert_eq!(with_unlisted.unlisted, 6);
    for include_unlisted in [false, true] {
        let counts = database.event_counts(include_unlisted, now).await.unwrap();
        for status in [
            None,
            Some(EventStatus::Live),
            Some(EventStatus::Running),
            Some(EventStatus::Completed),
            Some(EventStatus::Signed),
        ] {
            let listed = database
                .event_page(&page(status, include_unlisted, None, 100), now)
                .await
                .unwrap();
            assert_eq!(
                listed.len(),
                counts.of(status),
                "{status:?}, unlisted shown: {include_unlisted}"
            );
        }
    }

    // Unlisted events stay reachable by id.
    let direct = database.get_event(live_unlisted).await.unwrap().unwrap();
    assert!(direct.unlisted);
    let by_id = database.list_events(&[live_unlisted], 10).await.unwrap();
    assert_eq!(ids(by_id), vec![live_unlisted]);

    shutdown.cancel();
    bounded(task).await.unwrap().unwrap();
}

#[tokio::test]
async fn competing_settlements_commit_one_consistent_snapshot_and_reject_stale_writes() {
    let (directory, first, writer) = open(16).await;
    let (first_shutdown, first_task) = start(writer);
    let event = add(&first, 2).await;
    let participant = entry(event.id, "KORD");
    first
        .add_event_entries(event.id, vec![participant.clone()])
        .await
        .unwrap();
    first
        .set_settlement_block(
            event.id,
            SettlementBlock {
                code: "incomplete_readings".into(),
                message: "waiting for source".into(),
                checked_at: OffsetDateTime::now_utc(),
            },
            false,
        )
        .await
        .unwrap();
    // Separate writers reproduce overlapping processes against the same file,
    // rather than relying on the in-process write queue for serialization.
    let (second, writer) = Database::open(directory.path()).await.unwrap();
    let (second_shutdown, second_task) = start(writer);
    let reading = |value| {
        vec![Reading {
            target: "KORD".into(),
            metric: "temp_high".into(),
            baseline: Some(60.0),
            observed: Some(value),
        }]
    };
    let score = |value| {
        vec![EntryScore {
            id: participant.id,
            total_score: value * 10_000,
            base_score: value,
        }]
    };
    let first_signature = MaybeScalar::from_slice(&[1; 32]).unwrap();
    let second_signature = MaybeScalar::from_slice(&[2; 32]).unwrap();
    let (a, b) = bounded(async {
        tokio::join!(
            first.settle_event(
                event.id,
                reading(70.0),
                score(10),
                first_signature,
                crate::oracle::system_clock()
            ),
            second.settle_event(
                event.id,
                reading(50.0),
                score(20),
                second_signature,
                crate::oracle::system_clock()
            ),
        )
    })
    .await;
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_ne!(a, b, "exactly one process must finalize the event");
    let (expected_readings, expected_score, expected_signature) =
        if a == SettlementOutcome::Attested {
            (reading(70.0), 10, first_signature)
        } else {
            (reading(50.0), 20, second_signature)
        };
    // A slow worker can still reach these provisional writes after a different
    // worker signs. Neither operation may alter the committed evidence.
    bounded(second.replace_readings(event.id, reading(99.0)))
        .await
        .unwrap();
    bounded(first.update_entry_scores(score(99))).await.unwrap();
    assert_eq!(
        first.readings(&[event.id]).await.unwrap().remove(&event.id),
        Some(expected_readings)
    );
    let stored_entry = first.event_entries(event.id).await.unwrap().remove(0);
    assert_eq!(stored_entry.base_score, Some(expected_score));
    assert_eq!(stored_entry.score, Some(expected_score * 10_000));
    assert_eq!(
        first
            .get_event(event.id)
            .await
            .unwrap()
            .unwrap()
            .attestation,
        Some(expected_signature)
    );
    let blocks: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM event_settlement_blocks WHERE event_id = ?")
            .bind(event.id.to_string())
            .fetch_one(first.db.readers())
            .await
            .unwrap();
    assert_eq!(
        blocks, 0,
        "the block clears in the finalization transaction"
    );
    second_shutdown.cancel();
    bounded(second_task).await.unwrap().unwrap();
    first_shutdown.cancel();
    bounded(first_task).await.unwrap().unwrap();
}

#[tokio::test]
async fn failed_settlement_rolls_back_signature_scores_readings_and_block() {
    let (_directory, database, writer) = open(16).await;
    let (shutdown, task) = start(writer);
    let event = add(&database, 2).await;
    let participant = entry(event.id, "KORD");
    database
        .add_event_entries(event.id, vec![participant.clone()])
        .await
        .unwrap();
    let reading = Reading {
        target: "KORD".into(),
        metric: "temp_high".into(),
        baseline: Some(60.0),
        observed: Some(65.0),
    };
    database
        .replace_readings(event.id, vec![reading.clone()])
        .await
        .unwrap();
    let original = EntryScore {
        id: participant.id,
        total_score: 10_000,
        base_score: 10,
    };
    database.update_entry_scores(vec![original]).await.unwrap();
    let block = SettlementBlock {
        code: "incomplete_readings".into(),
        message: "waiting for source".into(),
        checked_at: OffsetDateTime::now_utc().replace_nanosecond(0).unwrap(),
    };
    database
        .set_settlement_block(event.id, block.clone(), false)
        .await
        .unwrap();
    let replacement = EntryScore {
        id: participant.id,
        total_score: 20_000,
        base_score: 20,
    };
    // Duplicate keys fail after signature, scores, and the first reading were
    // changed inside the transaction. None of those changes may become visible.
    assert!(matches!(
        database
            .settle_event(
                event.id,
                vec![reading.clone(), reading.clone()],
                vec![replacement],
                MaybeScalar::Zero,
                crate::oracle::system_clock(),
            )
            .await,
        Err(WriteError::Database(_))
    ));
    // A partial or foreign score set also cannot commit an attestation.
    for scores in [
        vec![],
        vec![replacement, replacement],
        vec![EntryScore {
            id: Uuid::now_v7(),
            ..replacement
        }],
    ] {
        assert!(matches!(
            database
                .settle_event(
                    event.id,
                    vec![reading.clone()],
                    scores,
                    MaybeScalar::Zero,
                    crate::oracle::system_clock()
                )
                .await,
            Err(WriteError::Database(_))
        ));
    }
    assert!(
        database
            .get_event(event.id)
            .await
            .unwrap()
            .unwrap()
            .attestation
            .is_none()
    );
    assert_eq!(
        database
            .readings(&[event.id])
            .await
            .unwrap()
            .remove(&event.id),
        Some(vec![reading])
    );
    let stored = database.event_entries(event.id).await.unwrap().remove(0);
    assert_eq!(stored.score, Some(original.total_score));
    assert_eq!(stored.base_score, Some(original.base_score));
    assert_eq!(
        database
            .settlement_blocks(&[event.id])
            .await
            .unwrap()
            .remove(&event.id),
        Some(block)
    );
    shutdown.cancel();
    bounded(task).await.unwrap().unwrap();
}

#[tokio::test]
async fn expiry_at_writer_admission_or_commit_rolls_back_all_settlement_evidence() {
    for checks_before_expiry in [0, 1] {
        let (_directory, database, writer) = open(16).await;
        let (shutdown, task) = start(writer);
        let event = add(&database, 2).await;
        let participant = entry(event.id, "KORD");
        database
            .add_event_entries(event.id, vec![participant.clone()])
            .await
            .unwrap();
        let expiry = event.signing_date + EXPIRY_AFTER_SIGNING;
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let clock: crate::oracle::Clock = Arc::new(move || {
            if calls.fetch_add(1, Ordering::SeqCst) < checks_before_expiry {
                expiry - TimeDuration::SECOND
            } else {
                expiry
            }
        });
        let outcome = database
            .settle_event(
                event.id,
                vec![Reading {
                    target: "KORD".into(),
                    metric: "temp_high".into(),
                    baseline: Some(60.0),
                    observed: Some(70.0),
                }],
                vec![EntryScore {
                    id: participant.id,
                    base_score: 10,
                    total_score: 10_000,
                }],
                MaybeScalar::Zero,
                clock,
            )
            .await
            .unwrap();
        assert_eq!(outcome, SettlementOutcome::Expired);
        assert!(
            database
                .get_event(event.id)
                .await
                .unwrap()
                .unwrap()
                .attestation
                .is_none()
        );
        assert!(
            database.event_entries(event.id).await.unwrap()[0]
                .score
                .is_none()
        );
        assert!(
            database
                .readings(&[event.id])
                .await
                .unwrap()
                .values()
                .all(Vec::is_empty)
        );
        shutdown.cancel();
        bounded(task).await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn settlement_blocks_survive_restart_and_cannot_modify_signed_events() {
    let (directory, database, writer) = open(16).await;
    let (shutdown, task) = start(writer);
    let event = add(&database, 3).await;
    let block = SettlementBlock {
        code: "incomplete_readings".into(),
        message: "KORD/rain_amt has no complete accumulation interval".into(),
        checked_at: OffsetDateTime::now_utc().replace_nanosecond(0).unwrap(),
    };
    database
        .set_settlement_block(event.id, block.clone(), false)
        .await
        .unwrap();
    shutdown.cancel();
    bounded(task).await.unwrap().unwrap();
    close_test_database(database).await;

    let (database, writer) = Database::open(directory.path()).await.unwrap();
    let (shutdown, task) = start(writer);
    assert_eq!(
        database
            .settlement_blocks(&[event.id])
            .await
            .unwrap()
            .remove(&event.id),
        Some(block.clone())
    );
    database
        .record_attestation(event.id, MaybeScalar::Zero)
        .await
        .unwrap();
    database
        .set_settlement_block(
            event.id,
            SettlementBlock {
                code: "must_not_replace".into(),
                ..block.clone()
            },
            false,
        )
        .await
        .unwrap();
    assert!(
        database
            .settlement_blocks(&[event.id])
            .await
            .unwrap()
            .is_empty()
    );
    let stored: String =
        sqlx::query_scalar("SELECT code FROM event_settlement_blocks WHERE event_id = ?")
            .bind(event.id.to_string())
            .fetch_one(database.db.readers())
            .await
            .unwrap();
    assert_eq!(stored, block.code);
    assert_eq!(
        database
            .get_event(event.id)
            .await
            .unwrap()
            .unwrap()
            .attestation,
        Some(MaybeScalar::Zero)
    );
    shutdown.cancel();
    bounded(task).await.unwrap().unwrap();
}

/// Only an event whose latest check found the published observations short
/// of its window counts as blocked on source coverage, and a later failure
/// of another kind takes it out of that count.
#[tokio::test]
async fn awaiting_attestation_counts_events_blocked_on_source_coverage_apart() {
    let (_directory, database, writer) = open(8).await;
    let (shutdown, task) = start(writer);
    let blocked = add(&database, 2).await;
    let attestable = add(&database, 2).await;
    for event in [&blocked, &attestable] {
        bounded(database.add_event_entries(event.id, vec![entry(event.id, "KORD")]))
            .await
            .unwrap();
    }
    let block = SettlementBlock {
        code: "source_unavailable".into(),
        message: "observation coverage is incomplete for [\"KJFK\"]".into(),
        checked_at: blocked.signing_date,
    };
    bounded(database.set_settlement_block(blocked.id, block.clone(), true))
        .await
        .unwrap();
    let failed = SettlementBlock {
        code: "processing_failed".into(),
        message: "database write failed".into(),
        ..block.clone()
    };
    bounded(database.set_settlement_block(attestable.id, failed.clone(), false))
        .await
        .unwrap();
    let oldest = blocked.signing_date.min(attestable.signing_date);
    let now = blocked.signing_date.max(attestable.signing_date) + TimeDuration::minutes(5);
    let awaiting = bounded(database.awaiting_attestation(now)).await.unwrap();
    assert_eq!(awaiting.count, 2);
    assert_eq!(awaiting.oldest_signing_date, Some(oldest));
    assert_eq!(awaiting.blocked_on_source_coverage, 1);
    assert_eq!(
        awaiting.oldest_attestable_signing_date,
        Some(attestable.signing_date)
    );

    let unsettleable = SettlementBlock {
        code: crate::events::BASELINE_UNAVAILABLE.into(),
        message: "no baseline".into(),
        ..block.clone()
    };
    bounded(database.set_settlement_block(blocked.id, unsettleable, false))
        .await
        .unwrap();
    let awaiting = bounded(database.awaiting_attestation(now)).await.unwrap();
    assert_eq!(awaiting.count, 2);
    assert_eq!(awaiting.blocked_on_source_coverage, 1);
    assert_eq!(awaiting.unsettleable, 1);
    assert_eq!(
        awaiting.oldest_attestable_signing_date,
        Some(attestable.signing_date)
    );

    bounded(database.set_settlement_block(blocked.id, failed, false))
        .await
        .unwrap();
    let awaiting = bounded(database.awaiting_attestation(now)).await.unwrap();
    assert_eq!(awaiting.count, 2);
    assert_eq!(awaiting.blocked_on_source_coverage, 0);
    assert_eq!(awaiting.oldest_attestable_signing_date, Some(oldest));
    shutdown.cancel();
    bounded(task).await.unwrap().unwrap();
}

/// The ETL stops reading an event at its DLC expiry. A blocked event stays
/// in the list: how long it waits between checks is the oracle's decision.
#[tokio::test]
async fn events_to_settle_skip_expired_events() {
    let (_directory, database, writer) = open(8).await;
    let (shutdown, task) = start(writer);
    let event = add(&database, 2).await;
    let signing = event.signing_date;
    let settle = |now: OffsetDateTime| {
        let database = &database;
        async move {
            let events = bounded(database.events_to_settle(now)).await.unwrap();
            events.iter().any(|candidate| candidate.id == event.id)
        }
    };
    assert!(settle(signing - TimeDuration::hours(1)).await);
    assert!(settle(signing + TimeDuration::hours(23)).await);
    assert!(
        !settle(signing + EXPIRY_AFTER_SIGNING).await,
        "an expired event refunds through its contract"
    );

    let block = SettlementBlock {
        code: "incomplete_readings".into(),
        message: "waiting for source".into(),
        checked_at: signing,
    };
    bounded(database.set_settlement_block(event.id, block, false))
        .await
        .unwrap();
    assert!(settle(signing + TimeDuration::minutes(1)).await);
    shutdown.cancel();
    bounded(task).await.unwrap().unwrap();
}

/// An event settled without entries is finished: it leaves processing, keeps
/// a null attestation, and cannot be settled, blocked, or signed afterwards.
#[tokio::test]
async fn an_event_settled_without_entries_leaves_processing() {
    let (_directory, database, writer) = open(8).await;
    let (shutdown, task) = start(writer);
    let empty = add(&database, 2).await;
    let entered = add(&database, 2).await;
    bounded(database.add_event_entries(entered.id, vec![entry(entered.id, "KORD")]))
        .await
        .unwrap();
    let block = |checked_at: OffsetDateTime| SettlementBlock {
        code: "source_unavailable".into(),
        message: "waiting for source".into(),
        checked_at,
    };
    let at = empty.signing_date;
    bounded(database.set_settlement_block(empty.id, block(at), false))
        .await
        .unwrap();
    let to_settle = |now: OffsetDateTime| {
        let database = &database;
        async move {
            let events = bounded(database.events_to_settle(now)).await.unwrap();
            events.iter().map(|event| event.id).collect::<Vec<_>>()
        }
    };
    let listed = to_settle(at).await;
    assert!(listed.contains(&empty.id) && listed.contains(&entered.id));

    assert!(
        !bounded(database.settle_without_entries(entered.id, at))
            .await
            .unwrap(),
        "an event with entries has an outcome to sign"
    );
    assert!(
        bounded(database.settle_without_entries(empty.id, at))
            .await
            .unwrap()
    );
    assert_eq!(to_settle(at).await, vec![entered.id]);
    let settled = database.get_event(empty.id).await.unwrap().unwrap();
    assert_eq!(settled.settled_without_entries_at, Some(at));
    assert!(settled.attestation.is_none());
    assert_eq!(settled.status(at), EventStatus::Completed);
    let blocks = database.settlement_blocks(&[empty.id]).await.unwrap();
    assert!(blocks.is_empty(), "the blocked reason goes with the event");

    // Settling is final: a later pass or a delayed failure changes nothing.
    let later = at + TimeDuration::minutes(5);
    assert!(
        !bounded(database.settle_without_entries(empty.id, later))
            .await
            .unwrap()
    );
    bounded(database.set_settlement_block(empty.id, block(later), false))
        .await
        .unwrap();
    let blocks = database.settlement_blocks(&[empty.id]).await.unwrap();
    assert!(blocks.is_empty());
    let settled = database.get_event(empty.id).await.unwrap().unwrap();
    assert_eq!(settled.settled_without_entries_at, Some(at));
    let unsettled = database.get_event(entered.id).await.unwrap().unwrap();
    assert_eq!(unsettled.settled_without_entries_at, None);
    shutdown.cancel();
    bounded(task).await.unwrap().unwrap();
}

#[tokio::test]
async fn authentication_claims_survive_restart_and_race_across_writers() {
    let (directory, database, writer) = open(8).await;
    let (stop, task) = start(writer);
    let expires_at = OffsetDateTime::now_utc().unix_timestamp() + 60;
    assert!(
        database
            .claim_auth_event("used".into(), expires_at, 8)
            .await
            .unwrap()
    );
    stop.cancel();
    bounded(task).await.unwrap().unwrap();
    let (first, first_writer) = Database::open(directory.path()).await.unwrap();
    let (second, second_writer) = Database::open(directory.path()).await.unwrap();
    let (stop_first, first_task) = start(first_writer);
    let (stop_second, second_task) = start(second_writer);
    assert!(
        !first
            .claim_auth_event("used".into(), expires_at, 8)
            .await
            .unwrap()
    );
    let (a, b) = tokio::join!(
        first.claim_auth_event("racing".into(), expires_at, 8),
        second.claim_auth_event("racing".into(), expires_at, 8),
    );
    assert_ne!(a.unwrap(), b.unwrap());
    let expired_at = OffsetDateTime::now_utc().unix_timestamp() - 1;
    assert!(
        first
            .claim_auth_event("expired".into(), expired_at, 8)
            .await
            .is_err()
    );
    stop_first.cancel();
    stop_second.cancel();
    bounded(first_task).await.unwrap().unwrap();
    bounded(second_task).await.unwrap().unwrap();
}

#[tokio::test]
async fn retry_backoff_lease_epoch_ms_recent_publications_and_event_store_guards() {
    let (_directory, database, writer) = open(16).await;
    let (shutdown, task) = start(writer);

    // 1. take_lease stores epoch ms (kills / -> % on unix_timestamp_nanos).
    assert!(
        bounded(database.take_lease("etl", "holder", Duration::from_secs(60)))
            .await
            .unwrap()
    );
    let expires_at: i64 = sqlx::query_scalar("SELECT expires_at FROM leases WHERE name = 'etl'")
        .fetch_one(database.db.readers())
        .await
        .unwrap();
    assert!(
        expires_at > 1_000_000_000_000,
        "expected epoch ms, got {expires_at}"
    );

    // 2. retry_while_open doubles delay each retry (5 + 10 + 20 = 35ms vs /2 = 8ms).
    tokio::time::pause();
    let started = tokio::time::Instant::now();
    let attempts = std::sync::atomic::AtomicUsize::new(0);
    let retry_result: Result<(), WriteError> = database
        .retry_while_open(|| {
            let n = attempts.fetch_add(1, Ordering::SeqCst);
            async move {
                if n < 3 {
                    Err(WriteError::Unavailable)
                } else {
                    Ok(())
                }
            }
        })
        .await;
    let elapsed = started.elapsed();
    tokio::time::resume();
    assert!(retry_result.is_ok());
    assert_eq!(attempts.load(Ordering::SeqCst), 4);
    assert!(
        elapsed >= Duration::from_millis(30),
        "expected exponential backoff >= 30ms, got {elapsed:?}"
    );

    // 3. claim_auth_event accepts exact expires_at == now (kills < -> <=).
    let events_store = database.events.clone();
    let claimed_at_exact_now = bounded(database.db.write(move |conn, now| {
        Box::pin(async move {
            events_store
                .claim_auth_event(conn, "exact-now-boundary", now.unix_timestamp(), 8, now)
                .await
                .map_err(WriteError::from)
        })
    }))
    .await
    .unwrap();
    assert!(claimed_at_exact_now);

    // 4. submit_event_entries rejects each individual closed condition independently.
    let now = OffsetDateTime::now_utc().replace_nanosecond(0).unwrap();
    let early_clock: crate::oracle::Clock = Arc::new(move || now);
    let attested_event = add(&database, 2).await;
    bounded(database.record_attestation(attested_event.id, MaybeScalar::Zero))
        .await
        .unwrap();
    assert_eq!(
        bounded(database.submit_event_entries(
            attested_event.id,
            attested_event.coordinator_pubkey.clone(),
            vec![
                entry(attested_event.id, "KORD"),
                entry(attested_event.id, "KSAW"),
            ],
            vec![],
            early_clock.clone(),
        ))
        .await
        .unwrap(),
        SubmitEntriesOutcome::Closed
    );

    let settled_empty = add(&database, 2).await;
    assert!(
        bounded(database.settle_without_entries(settled_empty.id, now))
            .await
            .unwrap()
    );
    assert_eq!(
        bounded(database.submit_event_entries(
            settled_empty.id,
            settled_empty.coordinator_pubkey.clone(),
            vec![
                entry(settled_empty.id, "KORD"),
                entry(settled_empty.id, "KSAW"),
            ],
            vec![],
            early_clock.clone(),
        ))
        .await
        .unwrap(),
        SubmitEntriesOutcome::Closed
    );

    let past_end = add(&database, 2).await;
    let closed_at = past_end.end_observation_date;
    let late_clock: crate::oracle::Clock = Arc::new(move || closed_at);
    assert_eq!(
        bounded(database.submit_event_entries(
            past_end.id,
            past_end.coordinator_pubkey.clone(),
            vec![entry(past_end.id, "KORD"), entry(past_end.id, "KSAW")],
            vec![],
            late_clock,
        ))
        .await
        .unwrap(),
        SubmitEntriesOutcome::Closed
    );

    // 5. settle_event rejects empty scores, wrong score count, and duplicate entry ids.
    let reading = vec![Reading {
        target: "KORD".into(),
        metric: "temp_high".into(),
        baseline: Some(60.0),
        observed: Some(70.0),
    }];
    let no_entries = add(&database, 2).await;
    assert!(
        bounded(database.settle_event(
            no_entries.id,
            reading.clone(),
            vec![],
            MaybeScalar::Zero,
            early_clock.clone(),
        ))
        .await
        .is_err()
    );

    let two_entries = add(&database, 2).await;
    let e1 = entry(two_entries.id, "KORD");
    let e2 = entry(two_entries.id, "KSAW");
    assert!(
        bounded(database.add_event_entries(two_entries.id, vec![e1.clone(), e2]))
            .await
            .unwrap()
    );
    let score_e1 = EntryScore {
        id: e1.id,
        base_score: 10,
        total_score: 100_000,
    };
    // Wrong count (1 score for 2 entries).
    assert!(
        bounded(database.settle_event(
            two_entries.id,
            reading.clone(),
            vec![score_e1],
            MaybeScalar::Zero,
            early_clock.clone(),
        ))
        .await
        .is_err()
    );
    // Duplicate entry id (2 scores, 1 distinct id).
    assert!(
        bounded(database.settle_event(
            two_entries.id,
            reading,
            vec![score_e1, score_e1],
            MaybeScalar::Zero,
            early_clock,
        ))
        .await
        .is_err()
    );

    // 6. queue_recent_publications accumulates rows across multiple relays and both stages.
    let relays = vec!["wss://r1.example.com".into(), "wss://r2.example.com".into()];
    let since = now.unix_timestamp();
    let queued =
        bounded(database.queue_recent_publications(since, relays.clone(), now.unix_timestamp()))
            .await
            .unwrap();
    // All events created above have signing_date > now; attested_event contributes both stages.
    assert!(queued >= 10, "expected >= 10 queued rows, got {queued}");
    assert_eq!(database.publication_backlog(&relays).await.unwrap(), queued);

    shutdown.cancel();
    bounded(task).await.unwrap().unwrap();
}

#[tokio::test]
async fn categorical_precip_phase_picks_round_trip_through_sqlite_migration() {
    let (_dir, database, writer) = open(8).await;
    let shutdown = CancellationToken::new();
    let task = tokio::spawn(writer.run(shutdown.clone()));

    let mut event = create_event_data(4);
    event.metrics = vec!["precip_phase".into()];
    event.number_of_values_per_entry = 1;
    bounded(database.add_event(&event)).await.unwrap();

    let entries: Vec<Entry> = [
        ValueOptions::Dry,
        ValueOptions::Rain,
        ValueOptions::Mix,
        ValueOptions::Snow,
    ]
    .into_iter()
    .map(|option| Entry {
        id: Uuid::now_v7(),
        event_id: event.id,
        picks: vec![Pick {
            target: "KORD".into(),
            metric: "precip_phase".into(),
            prediction: option,
            captain: false,
        }],
        score: None,
        base_score: None,
    })
    .collect();
    bounded(database.add_event_entries(event.id, entries.clone()))
        .await
        .unwrap();

    for expected in &entries {
        let stored = database
            .event_entry(event.id, expected.id)
            .await
            .unwrap()
            .expect("entry stored");
        assert_eq!(stored.picks, expected.picks);
    }

    shutdown.cancel();
    bounded(task).await.unwrap().unwrap();
}
