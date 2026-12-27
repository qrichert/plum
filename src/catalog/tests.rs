use super::*;
use crate::fingerprint::Fingerprint;
use crate::identity::Stamp;
use crate::review::Decision;
use crate::test_support::Fixture;

#[test]
fn version_one_preserves_actions_when_enabling_fingerprints() {
    let dir = Fixture::new();
    let db = Connection::open(dir.database()).unwrap();
    db.execute_batch(include_str!("schema.sql")).unwrap();
    db.execute_batch(
        "INSERT INTO files(volume,relative,path,reliable,size,mark)
         VALUES('drive',x'61',x'2f61',1,5,1);
         INSERT INTO actions(file,revision,before_mark,after_mark)
         VALUES(1,1,0,1);",
    )
    .unwrap();
    drop(db);
    let catalog = Catalog::open(&dir.database()).unwrap();
    assert_eq!(catalog.hash_counts().unwrap(), (0, 1));
    assert_eq!(catalog.pending(0).unwrap(), [1]);
    let pending = catalog.pending_file(1).unwrap().unwrap();
    assert_eq!(pending.token.decision(), Some(Decision::Skip));
    catalog.pin(pending.token).unwrap();
    assert_eq!(catalog.undo_target().unwrap(), Some(pending.token));
    assert!(!catalog.hashing_paused().unwrap());
    catalog.pause_hashing(true).unwrap();
    drop(catalog);
    assert!(
        Catalog::open(&dir.database())
            .unwrap()
            .hashing_paused()
            .unwrap()
    );
}

#[test]
fn failed_migration_leaves_the_original_catalog_intact() {
    let dir = Fixture::new();
    let db = Connection::open(dir.database()).unwrap();
    db.execute_batch(include_str!("schema.sql")).unwrap();
    db.execute_batch("CREATE INDEX by_sample ON files(size)")
        .unwrap();
    assert!(Catalog::open(&dir.database()).is_err());
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        1
    );
    db.execute_batch("DROP INDEX by_sample").unwrap();
    assert!(Catalog::open(&dir.database()).is_ok());
}

#[test]
fn a_sample_alone_never_confirms_identical_contents() {
    let dir = Fixture::new();
    let mut catalog = Catalog::open(&dir.database()).unwrap();
    let a = observation(1);
    let mut b = observation(2);
    b.stamp.size = a.stamp.size;
    catalog.merge(&[a, b]).unwrap();
    let first = catalog.pending_file(1).unwrap().unwrap();
    let second = catalog.pending_file(2).unwrap().unwrap();
    assert!(catalog.needs_sample(1).unwrap());
    let partial = Fingerprint {
        sample: [7; 16],
        digest: None,
    };
    for job in [&first, &second] {
        assert!(catalog.record_fingerprint(job, &partial).unwrap());
    }
    assert_eq!(catalog.sample_peer(1).unwrap(), Some(2));
    assert!(catalog.copy_group(first.token).unwrap().is_none());
    for (job, digest) in [(&first, [3; 32]), (&second, [5; 32])] {
        assert!(
            catalog
                .record_fingerprint(
                    job,
                    &Fingerprint {
                        sample: partial.sample,
                        digest: Some(digest)
                    }
                )
                .unwrap()
        );
    }
    assert!(catalog.copy_group(first.token).unwrap().is_none());
    assert_eq!(catalog.hash_counts().unwrap(), (2, 2));
}

#[test]
fn an_offline_match_survives_reopening_and_an_intervening_decision() {
    let dir = Fixture::new();
    let mut catalog = Catalog::open(&dir.database()).unwrap();
    let a = observation(1);
    catalog.merge(std::slice::from_ref(&a)).unwrap();
    let first = catalog.pending_file(1).unwrap().unwrap();
    catalog.change(first.token, Some(Decision::Keep)).unwrap();
    let hash = Fingerprint {
        sample: [1; 16],
        digest: Some([2; 32]),
    };
    assert!(catalog.record_fingerprint(&first, &hash).unwrap());
    drop(catalog);
    let mut catalog = Catalog::open(&dir.database()).unwrap();
    let mut b = a;
    b.volume = "drive B".into();
    catalog.merge(&[b]).unwrap();
    let second = catalog.pending_file(2).unwrap().unwrap();
    assert!(catalog.record_fingerprint(&second, &hash).unwrap());
    let group = catalog.copy_group(second.token).unwrap().unwrap();
    let peers = catalog.peers(group, 0, i64::MAX, 32, false).unwrap();
    assert_eq!(peers.len(), 1);
    assert_eq!(peers[0].file.volume, "drive A");
    assert_eq!(peers[0].token.decision(), Some(Decision::Keep));
    assert!(catalog.lookup(peers[0].token).unwrap().is_none());
    assert_eq!(catalog.counts().unwrap().remaining, 1);
    catalog
        .db
        .execute("UPDATE files SET missing=1 WHERE id=1", [])
        .unwrap();
    assert!(catalog.copy_group(second.token).unwrap().is_none());
}

#[test]
fn replacement_loses_completed_evidence_and_rejects_late_results() {
    let dir = Fixture::new();
    let mut catalog = Catalog::open(&dir.database()).unwrap();
    let mut file = observation(1);
    catalog.merge(std::slice::from_ref(&file)).unwrap();
    let old = catalog.pending_file(1).unwrap().unwrap();
    let hash = Fingerprint {
        sample: [3; 16],
        digest: Some([2; 32]),
    };
    catalog.record_fingerprint(&old, &hash).unwrap();
    catalog.merge(std::slice::from_ref(&file)).unwrap();
    assert_eq!(catalog.hash_counts().unwrap(), (1, 1));
    file.stamp.object = Some(vec![42]);
    catalog.merge(&[file]).unwrap();
    assert_eq!(catalog.hash_counts().unwrap(), (0, 1));
    assert!(!catalog.record_fingerprint(&old, &hash).unwrap());
    let replacement = catalog.pending_file(1).unwrap().unwrap();
    assert_ne!(replacement.token.revision, old.token.revision);
}

#[test]
fn reselecting_a_remounted_root_keeps_nested_exclusions() {
    let dir = Fixture::new();
    let mut catalog = Catalog::open(&dir.database()).unwrap();
    let trip = dir.0.join("Trip");
    let private = trip.join("private");
    fs::create_dir_all(&private).unwrap();
    catalog.add(std::slice::from_ref(&trip), false).unwrap();
    catalog.add(std::slice::from_ref(&private), true).unwrap();
    if !Volume::read(&trip).unwrap().reliable {
        return;
    }

    // Simulate the saved paths from a different mount point.
    let old = dir.0.join("old/Trip");
    catalog
        .db
        .execute(
            "UPDATE sources SET path=CASE WHEN exclude THEN ?1 ELSE ?2 END",
            params![encode(&old.join("private")), encode(&old)],
        )
        .unwrap();
    catalog.add(std::slice::from_ref(&trip), false).unwrap();
    let sources = catalog.sources().unwrap();
    assert_eq!(sources.len(), 2);
    assert!(selected(&trip.join("landscape.jpg"), &sources));
    assert!(!selected(&private.join("photo.jpg"), &sources));
}

#[test]
fn only_the_verified_version_inherits_a_decision() {
    let dir = Fixture::new();
    let mut catalog = Catalog::open(&dir.database()).unwrap();
    let mut file = observation(1);
    catalog.merge(&[file.clone()]).unwrap();
    let token = catalog
        .next_candidate(Sort::Largest, None, false)
        .unwrap()
        .unwrap();
    catalog.change(token, Some(Decision::Delete)).unwrap();
    catalog.merge(&[file.clone()]).unwrap();
    assert_eq!(catalog.counts().unwrap().rejected, 1);

    file.stamp.object = Some(vec![9]);
    catalog.merge(&[file]).unwrap();
    assert_eq!(catalog.counts().unwrap().rejected, 0);
    assert!(catalog.change(token, Some(Decision::Keep)).is_err());
    assert!(catalog.undo_target().unwrap().is_none());
}

#[test]
fn another_drive_at_the_same_path_starts_undecided() {
    let dir = Fixture::new();
    let mut catalog = Catalog::open(&dir.database()).unwrap();
    let mut file = observation(1);
    catalog.merge(&[file.clone()]).unwrap();
    let token = catalog
        .next_candidate(Sort::Path, None, false)
        .unwrap()
        .unwrap();
    catalog.change(token, Some(Decision::Keep)).unwrap();
    catalog.begin_scan().unwrap();
    file.volume = "drive B".into();
    catalog.merge(&[file]).unwrap();
    let fresh = catalog
        .next_candidate(Sort::Path, None, false)
        .unwrap()
        .unwrap();
    assert_ne!(token.id, fresh.id);
    assert!(catalog.undo_target().unwrap().is_none());
    assert_eq!(catalog.counts().unwrap().kept, 1);
}

#[test]
fn a_second_instance_cannot_write_the_same_library() {
    let dir = Fixture::new();
    let first = Catalog::open(&dir.database()).unwrap();
    assert!(Catalog::open(&dir.database()).is_err());
    drop(first);
    Catalog::open(&dir.database()).unwrap();
}

#[test]
fn newer_schemas_are_left_alone() {
    let dir = Fixture::new();
    let db = Connection::open(dir.database()).unwrap();
    db.execute_batch("PRAGMA user_version=9").unwrap();
    assert!(Catalog::open(&dir.database()).is_err());
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        9
    );
}

#[test]
fn actions_survive_reopening_and_offline_sources() {
    let dir = Fixture::new();
    let mut catalog = Catalog::open(&dir.database()).unwrap();
    let observations = [observation(1), observation(2)];
    catalog.merge(&observations).unwrap();
    let keep = catalog
        .next_candidate(Sort::Largest, None, false)
        .unwrap()
        .unwrap();
    catalog.change(keep, Some(Decision::Keep)).unwrap();
    let reject = catalog
        .next_candidate(Sort::Largest, None, false)
        .unwrap()
        .unwrap();
    catalog.change(reject, Some(Decision::Delete)).unwrap();
    drop(catalog);

    let mut reopened = Catalog::open(&dir.database()).unwrap();
    assert!(reopened.undo_target().unwrap().is_none());
    assert!(!reopened.saved(true, 0, 1).unwrap()[0].available);
    reopened.merge(&observations).unwrap();
    assert!(
        reopened
            .next_candidate(Sort::Largest, None, false)
            .unwrap()
            .is_none()
    );
    let last = reopened.undo_target().unwrap().unwrap();
    assert_eq!(last.decision(), Some(Decision::Delete));
    assert_eq!(last.id, reject.id);
}

#[test]
fn failed_write_rolls_back_both_the_action_and_the_queue() {
    let dir = Fixture::new();
    let mut catalog = Catalog::open(&dir.database()).unwrap();
    catalog.merge(&[observation(1)]).unwrap();
    let item = catalog
        .next_candidate(Sort::Path, None, false)
        .unwrap()
        .unwrap();
    catalog
        .db
        .execute_batch(
            "CREATE TEMP TRIGGER simulate_error BEFORE UPDATE ON eligible
        BEGIN SELECT RAISE(ABORT,'write failure'); END;",
        )
        .unwrap();
    assert!(catalog.change(item, Some(Decision::Delete)).is_err());
    assert_eq!(catalog.current(item.id).unwrap(), Some(item));
    assert_eq!(catalog.counts().unwrap().remaining, 1);
    let count: i64 = catalog
        .db
        .query_row("SELECT COUNT(*) FROM actions", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 0);
}

#[test]
fn an_unverified_revision_never_inherits_a_rejection() {
    let dir = Fixture::new();
    let mut catalog = Catalog::open(&dir.database()).unwrap();
    let mut candidate = observation(1);
    candidate.reliable = false;
    catalog.merge(std::slice::from_ref(&candidate)).unwrap();
    let original = catalog
        .next_candidate(Sort::Path, None, false)
        .unwrap()
        .unwrap();
    catalog.change(original, Some(Decision::Delete)).unwrap();
    catalog.begin_scan().unwrap();
    catalog.merge(&[candidate]).unwrap();
    let fresh = catalog
        .next_candidate(Sort::Path, None, false)
        .unwrap()
        .unwrap();
    assert_ne!(original.revision, fresh.revision);
    assert!(catalog.undo_target().unwrap().is_none());
}

#[test]
fn rename_preserves_only_a_confirmed_move() {
    let dir = Fixture::new();
    let mut catalog = Catalog::open(&dir.database()).unwrap();
    let old = dir.0.join("old.jpg");
    let new = dir.0.join("new.jpg");
    fs::write(&old, b"original").unwrap();
    let file = Observation::read(&old).unwrap();
    let reliable = file.reliable && file.stamp.created.is_some() && file.stamp.links == Some(1);
    catalog.merge(&[file]).unwrap();
    let original = catalog
        .next_candidate(Sort::Path, None, false)
        .unwrap()
        .unwrap();
    catalog.decide(original, Decision::Keep).unwrap();
    fs::rename(old, &new).unwrap();
    catalog.begin_scan().unwrap();
    catalog.merge(&[Observation::read(&new).unwrap()]).unwrap();
    if reliable {
        let saved = catalog.saved(true, 0, 1).unwrap();
        assert_eq!(saved[0].path, new);
        assert!(saved[0].available);
        assert_eq!(catalog.counts().unwrap().remaining, 0);
    } else {
        assert_eq!(catalog.counts().unwrap().remaining, 1);
    }
}

#[test]
fn sort_order_is_stable_and_saved() {
    let dir = Fixture::new();
    let mut catalog = Catalog::open(&dir.database()).unwrap();
    let mut files = [observation(2), observation(1), observation(3)];
    files[0].stamp.modified = Some(30);
    files[2].stamp.modified = Some(30);
    catalog.merge(&files).unwrap();
    for (sort, expected) in [(Sort::Path, 1), (Sort::Largest, 2), (Sort::Newest, 0)] {
        let token = catalog.next_candidate(sort, None, false).unwrap().unwrap();
        assert_eq!(catalog.lookup(token).unwrap().unwrap(), files[expected]);
    }
    catalog.set_sort(Sort::Newest).unwrap();
    drop(catalog);
    assert_eq!(
        Catalog::open(&dir.database()).unwrap().sort().unwrap(),
        Sort::Newest
    );
}

#[test]
#[ignore = "Measures a large catalog separately from the fast suite."]
fn large_index_uses_ordered_lookups() {
    use std::time::Instant;

    let dir = Fixture::new();
    let mut catalog = Catalog::open(&dir.database()).unwrap();
    let start = Instant::now();
    for batch in 0..1000 {
        let files = (0..100)
            .map(|id| observation(batch * 100 + id))
            .collect::<Vec<_>>();
        catalog.merge(&files).unwrap();
    }
    println!("100,000 observations in {:?}", start.elapsed());
    let start = Instant::now();
    for _ in 0..10 {
        for sort in [Sort::Largest, Sort::Newest, Sort::Path] {
            let token = catalog.next_candidate(sort, None, false).unwrap().unwrap();
            assert!(catalog.lookup(token).unwrap().is_some());
        }
        assert_eq!(catalog.counts().unwrap().remaining, 100_000);
    }
    println!(
        "Ten sets of three lookups and counts in {:?}",
        start.elapsed()
    );
    let before = fs::metadata(dir.database()).unwrap().len();
    assert_eq!(catalog.pending(90_000).unwrap().len(), 64);
    catalog
        .db
        .execute(
            "UPDATE files SET size=1,sample=zeroblob(16),digest=zeroblob(32) WHERE id<=50000",
            [],
        )
        .unwrap();
    let after = fs::metadata(dir.database()).unwrap().len();
    println!("Database before and after 50,000 fingerprints: {before} / {after} bytes");
    let group = catalog
        .copy_group(catalog.current(1).unwrap().unwrap())
        .unwrap()
        .unwrap();
    for backwards in [false, true] {
        let peers = catalog.peers(group, 25_000, 40_000, 32, backwards).unwrap();
        assert_eq!(peers.len(), 32);
        assert_eq!(peers[0].token.id, if backwards { 40_000 } else { 25_001 });
    }
    assert_eq!(catalog.hash_counts().unwrap(), (50_000, 100_000));
    for (sql, params) in [
        (Sort::Largest.next_fresh(), params![false]),
        (Sort::Newest.next_fresh(), params![false]),
        (Sort::Path.next_fresh(), params![false]),
        (review::NEXT_SKIPPED.to_owned(), params![100, false]),
        (copies::PENDING.to_owned(), params![90_000]),
        (
            format!("{} ORDER BY id LIMIT ?6", copies::PEERS),
            params![1, [0_u8; 32], 1, 25_000, 40_000, 32],
        ),
    ] {
        let plan = catalog
            .db
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap()
            .query_map(params, |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        println!("{plan:?}");
        assert!(plan.iter().all(|step| !step.contains("TEMP B-TREE")));
    }
}

fn observation(index: u64) -> Observation {
    let relative = PathBuf::from(format!("trip/{index}.mp4"));
    Observation {
        path: Path::new("/drive").join(&relative),
        relative,
        volume: "drive A".into(),
        reliable: true,
        stamp: Stamp {
            object: Some(index.to_le_bytes().to_vec()),
            size: index,
            modified: Some(20),
            created: Some(10),
            changed: Some(20),
            links: Some(1),
        },
    }
}
