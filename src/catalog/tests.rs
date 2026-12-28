use super::*;
use crate::fingerprint::Fingerprint;
use crate::identity::Stamp;
use crate::review::Decision;
use crate::scan::{MediaKind, selected};
use crate::test_support::Fixture;

#[test]
fn duplicate_totals_group_full_hashes_by_size_and_count_distinct_objects() {
    let dir = Fixture::new();
    let mut catalog = catalog_with_synthetic_includes(&dir);
    let fingerprints = [
        (10, Some(1)),
        (10, Some(1)),
        (10, Some(1)),
        (20, Some(1)),
        (20, Some(1)),
        (10, Some(2)),
        (10, Some(2)),
        (10, None),
        (10, None),
        (10, Some(3)),
        (10, Some(1)),
    ];
    let mut files: Vec<_> = (1..=11).map(observation).collect();
    for (file, (size, _)) in files.iter_mut().zip(fingerprints) {
        file.stamp.size = size;
    }
    files[0].stamp.links = Some(2);
    files[1].stamp = files[0].stamp.clone();
    files[2].stamp.object = files[0].stamp.object.clone();
    files[2].volume = "drive B".into();
    files[5].reliable = false;
    files[6].reliable = false;
    files[6].stamp.object = files[5].stamp.object.clone();
    catalog.merge(&files).unwrap();
    for (id, (_, digest)) in (1..).zip(fingerprints) {
        let item = catalog.pending_file(id).unwrap().unwrap();
        let fingerprint = Fingerprint {
            sample: [42; 16],
            digest: digest.map(|byte| [byte; 32]),
        };
        assert_eq!(
            catalog.record_fingerprint(&item, &fingerprint).unwrap(),
            HashUpdate::Recorded
        );
    }
    catalog
        .db
        .execute_batch(
            "DELETE FROM eligible WHERE id IN (6,7);
             UPDATE files SET missing=1 WHERE id=11;",
        )
        .unwrap();

    assert_eq!(
        catalog.duplicate_totals(None).unwrap(),
        DuplicateTotals {
            extra_files: 4,
            duplicated: 40,
            recoverable: 30,
        }
    );
    let token = catalog.current(1).unwrap().unwrap();
    let group = catalog.copy_group(token).unwrap().unwrap();
    assert_eq!(
        catalog.duplicate_totals(Some(group)).unwrap(),
        DuplicateTotals {
            extra_files: 2,
            duplicated: 10,
            recoverable: 10,
        }
    );
}

#[test]
fn duplicate_export_compares_numbers_in_folders_and_filenames() {
    let dir = Fixture::new();
    let mut catalog = catalog_with_synthetic_includes(&dir);
    let names = [
        "1.jpg",
        "2.jpg",
        "02.jpg",
        "10.jpg",
        "11.jpg",
        "99999999999999999999999999999.jpg",
        "100000000000000000000000000000.jpg",
    ];
    let mut expected = Vec::new();
    for folder in ["roll2", "roll10"] {
        for name in names {
            let mut file = observation(expected.len() as u64 + 1);
            file.relative = Path::new("trip").join(folder).join(name);
            file.path = Path::new("/drive").join(&file.relative);
            file.stamp.size = 10;
            expected.push(file.path.display().to_string());
            catalog.merge(&[file]).unwrap();
        }
    }
    catalog
        .db
        .execute("UPDATE files SET digest=zeroblob(32)", [])
        .unwrap();
    for mode in [DuplicateExport::OmitFirst, DuplicateExport::OmitShallowest] {
        let mut output = Vec::new();
        catalog.export_duplicates(mode, &mut output).unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            expected[1..].join("\n") + "\n"
        );
    }
}

#[test]
fn duplicate_exports_use_visible_full_matches_in_group_order_for_every_strategy() {
    let dir = Fixture::new();
    let mut catalog = catalog_with_synthetic_includes(&dir);
    let entries = [
        ("b-large-b.jpg", 20, Some(2), "drive A"),
        ("zz-unchecked.jpg", 10, Some(2), "another drive"),
        ("a-second-b.jpg", 10, Some(8), "drive A"),
        ("private/hidden.jpg", 10, Some(5), "drive A"),
        ("y-shallow.jpg", 10, Some(2), "drive A"),
        ("b-large-a.jpg", 20, Some(2), "drive A"),
        ("sample-a.jpg", 10, None, "drive A"),
        ("u/deep.jpg", 10, Some(2), "drive A"),
        ("singleton.jpg", 10, Some(5), "drive A"),
        ("a-second-a.jpg", 10, Some(8), "drive A"),
        ("z-offline.jpg", 10, Some(2), "drive B"),
        ("sample-b.jpg", 10, None, "drive A"),
        ("00-missing.jpg", 10, Some(2), "drive A"),
    ];
    let files: Vec<_> = entries
        .iter()
        .enumerate()
        .map(|(index, (name, size, _, volume))| {
            let mut file = observation(index as u64 + 1);
            let suffix: PathBuf = name.split('/').collect();
            file.relative = Path::new("trip").join(suffix);
            file.path = Path::new("/drive").join(&file.relative);
            file.volume = (*volume).to_owned();
            file.stamp.size = *size;
            file
        })
        .collect();
    catalog.merge(&files).unwrap();
    for (id, (_, _, digest, _)) in (1..).zip(entries) {
        let job = catalog.pending_file(id).unwrap().unwrap();
        let fingerprint = Fingerprint {
            sample: [42; 16],
            digest: digest.map(|byte| [byte; 32]),
        };
        assert_eq!(
            catalog.record_fingerprint(&job, &fingerprint).unwrap(),
            HashUpdate::Recorded
        );
    }
    for (id, decision) in [
        (1, Decision::Skip),
        (3, Decision::Delete),
        (5, Decision::Keep),
    ] {
        let token = catalog.current(id).unwrap().unwrap();
        catalog.change(token, Some(decision)).unwrap();
    }
    let unchecked = catalog
        .sources()
        .unwrap()
        .into_iter()
        .find(|source| source.volume == "another drive")
        .unwrap();
    catalog.toggle(unchecked.id, false).unwrap();
    let excluded = Path::new("trip").join("private");
    catalog
        .db
        .execute(
            "INSERT INTO sources(volume,relative,path,enabled,exclude) VALUES('drive A',?1,?2,1,1)",
            params![
                encode(&excluded),
                encode(&Path::new("/drive").join(&excluded))
            ],
        )
        .unwrap();
    load_folder_rules(&catalog.db).unwrap();
    catalog
        .db
        .execute_batch(
            "DELETE FROM eligible WHERE id IN (2,11,13);
             UPDATE files SET missing=1 WHERE id=13;",
        )
        .unwrap();

    let decisions = || [1, 3, 5].map(|id| catalog.current(id).unwrap().unwrap());
    let before = decisions();
    let undo = catalog.undo_target().unwrap();
    for (strategy, order) in [
        (DuplicateExport::All, &[8, 5, 11, 2, 10, 3, 6, 1][..]),
        (DuplicateExport::OmitFirst, &[5, 11, 2, 3, 1][..]),
        (DuplicateExport::OmitShallowest, &[8, 11, 2, 3, 1][..]),
    ] {
        let mut output = Vec::new();
        catalog.export_duplicates(strategy, &mut output).unwrap();
        let expected: Vec<_> = order
            .iter()
            .map(|&id| files[id - 1].path.to_str().unwrap())
            .collect();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            expected.join("\n") + "\n"
        );
    }
    assert_eq!(decisions(), before);
    assert_eq!(catalog.undo_target().unwrap(), undo);
}

#[test]
fn recoverable_bytes_leave_an_accessible_object_and_respect_excluded_links() {
    let dir = Fixture::new();
    let excluded = dir.0.join("private");
    let partial = dir.0.join("partly-accessible");
    let offline = dir.0.join("offline");
    fs::create_dir(&excluded).unwrap();
    let mut files: Vec<_> = (1..=6).map(observation).collect();
    for (file, path) in files.iter_mut().zip([
        partial.join("first.jpg"),
        excluded.join("first-link.jpg"),
        partial.join("second.jpg"),
        excluded.join("second-link.jpg"),
        dir.0.join("independent.jpg"),
        offline.join("copy.jpg"),
    ]) {
        file.path = path;
        file.stamp.size = 10;
    }
    files[0].stamp.links = Some(2);
    files[1].stamp = files[0].stamp.clone();
    files[2].stamp.links = Some(2);
    files[3].stamp = files[2].stamp.clone();
    let mut catalog = catalog_with_synthetic_includes(&dir);
    catalog.merge(&files).unwrap();
    catalog
        .db
        .execute(
            "UPDATE files SET sample=zeroblob(16),digest=zeroblob(32)",
            [],
        )
        .unwrap();
    catalog.withdraw(&offline).unwrap();
    assert_eq!(catalog.duplicate_totals(None).unwrap().recoverable, 20);

    catalog.add(&[excluded], true).unwrap();
    assert_eq!(
        catalog.duplicate_totals(None).unwrap(),
        DuplicateTotals {
            extra_files: 3,
            duplicated: 30,
            recoverable: 10,
        }
    );
    catalog.withdraw(&partial).unwrap();
    assert_eq!(catalog.duplicate_totals(None).unwrap().recoverable, 0);
}

#[test]
fn keeping_one_copy_rolls_back_the_group_if_a_peer_has_a_new_decision() {
    let dir = Fixture::new();
    let mut catalog = catalog_with_synthetic_includes(&dir);
    catalog
        .merge(&[observation(1), observation(2), observation(3)])
        .unwrap();
    let [origin, peer, stale] = [1, 2, 3].map(|id| catalog.current(id).unwrap().unwrap());
    catalog.change(stale, Some(Decision::Keep)).unwrap();
    let undo = catalog.undo_target().unwrap();
    for action in [CopyAction::KeepCurrent, CopyAction::DeleteAll] {
        assert!(
            catalog
                .decide_copies(action, origin, &[peer, stale])
                .is_err()
        );
    }
    assert_eq!(catalog.current(1).unwrap(), Some(origin));
    assert_eq!(catalog.current(2).unwrap(), Some(peer));
    assert_eq!(catalog.undo_target().unwrap(), undo);
}

#[test]
fn kept_folder_includes_subfolders_but_stops_at_exclusions_siblings_and_other_drives() {
    let dir = Fixture::new();
    let trip = dir.0.join("trip");
    let private = trip.join("private");
    fs::create_dir_all(&private).unwrap();
    let mut catalog = catalog_with_synthetic_includes(&dir);
    let mut files: Vec<_> = (1..=7).map(observation).collect();
    files[4].volume = "another drive".into();
    for (file, name) in files.iter_mut().zip([
        "trip/one.jpg",
        "trip/day/two.jpg",
        "trip/private/three.jpg",
        "trip 2/one.jpg",
        "trip/one.jpg",
        "trip/skip.jpg",
        "trip/rejected.jpg",
    ]) {
        file.path = dir.0.join(name);
    }
    catalog.merge(&files).unwrap();
    for id in 1..=7 {
        let decision = match id {
            6 => Decision::Skip,
            7 => Decision::Delete,
            _ => Decision::Keep,
        };
        let item = catalog.current(id).unwrap().unwrap();
        catalog.change(item, Some(decision)).unwrap();
    }
    catalog.add(&[private], true).unwrap();
    catalog.select_kept_folder("drive A", &trip).unwrap();
    catalog.select_kept_folder("drive A", &trip).unwrap();
    assert_eq!(catalog.saved_selected().unwrap(), 2);
    catalog.reset_selection(2).unwrap();
    assert_eq!(catalog.saved_selected().unwrap(), 0);
    let source = catalog
        .sources()
        .unwrap()
        .into_iter()
        .find(|source| source.exclude)
        .unwrap();
    catalog.toggle(source.id, false).unwrap();
    let counts = catalog.counts().unwrap();
    assert_eq!((counts.kept, counts.skipped, counts.rejected), (3, 1, 1));
    for id in 1..=5 {
        let decision = catalog.current(id).unwrap().unwrap().decision();
        assert_eq!(decision, (id > 2).then_some(Decision::Keep));
    }
}

#[cfg(unix)]
#[test]
fn path_export_reports_non_utf8_names_without_lossy_conversion() {
    use std::os::unix::ffi::OsStrExt;

    let dir = Fixture::new();
    let mut catalog = catalog_with_synthetic_includes(&dir);
    let mut file = observation(1);
    file.path
        .set_file_name(std::ffi::OsStr::from_bytes(b"z\xff.mp4"));
    catalog.merge(&[file]).unwrap();
    let token = catalog.current(1).unwrap().unwrap();
    catalog.change(token, Some(Decision::Keep)).unwrap();
    let mut bytes = Vec::new();
    assert!(catalog.export_paths(Decision::Keep, &mut bytes).is_err());
    assert_eq!(bytes, b"");
}

#[test]
fn kept_selection_rolls_back_every_action_if_a_selected_name_changes() {
    let dir = Fixture::new();
    let mut catalog = catalog_with_synthetic_includes(&dir);
    let files = [observation(1), observation(2)];
    catalog.merge(&files).unwrap();
    for id in 1..=2 {
        let token = catalog.current(id).unwrap().unwrap();
        catalog.change(token, Some(Decision::Keep)).unwrap();
    }
    let undo = catalog.undo_target().unwrap();
    catalog
        .select_kept_folder("drive A", files[0].path.parent().unwrap())
        .unwrap();
    catalog
        .db
        .execute("UPDATE files SET path=?1 WHERE id=2", [encode(&dir.0)])
        .unwrap();
    assert!(catalog.reset_selection(2).is_err());
    assert_eq!(catalog.counts().unwrap().kept, 2);
    assert_eq!(catalog.undo_target().unwrap(), undo);
    assert_eq!(catalog.saved_selected().unwrap(), 2);
}

#[test]
fn unskip_rolls_back_if_a_file_was_skipped_again() {
    let dir = Fixture::new();
    let mut catalog = catalog_with_synthetic_includes(&dir);
    catalog.merge(&[observation(1), observation(2)]).unwrap();
    for id in 1..=2 {
        let token = catalog.current(id).unwrap().unwrap();
        catalog.change(token, Some(Decision::Skip)).unwrap();
    }
    for row in catalog.saved(Decision::Skip, 0, 2).unwrap() {
        catalog
            .select_saved_file(row.token, &row.file.path, true)
            .unwrap();
    }
    catalog
        .db
        .execute("UPDATE files SET mark=99 WHERE id=2", [])
        .unwrap();
    let undo = catalog.undo_target().unwrap();
    assert!(catalog.reset_selection(2).is_err());
    assert_eq!(catalog.saved_skips().unwrap(), 2);
    assert_eq!(catalog.undo_target().unwrap(), undo);
}

#[test]
fn rejected_folder_selection_spans_pages_but_respects_drives_and_subfolders() {
    let dir = Fixture::new();
    let mut catalog = catalog_with_synthetic_includes(&dir);
    let mut nested = observation(3);
    nested.path = nested.path.parent().unwrap().join("day/3.mp4");
    let mut other = observation(1);
    other.volume = "drive B".into();
    reject_files(
        &mut catalog,
        &[observation(1), observation(2), nested, other],
    );
    catalog.begin_rejections().unwrap();
    let first = catalog.rejections(0, 1, false).unwrap().remove(0);
    let folder = Selection::Folder(first.token, first.file.path);
    catalog.select_rejections(&folder, true).unwrap();
    let rows = catalog.rejections(1, 3, false).unwrap();
    let second = rows[0].rejection.as_ref().unwrap();
    assert!(rows[0].selected);
    assert_eq!(second.folder.count, 2);
    assert_eq!(second.folder.bytes, 3);
    assert_eq!(second.drive.bytes, 6);
    assert!(rows[1..].iter().all(|row| !row.selected));
    assert_eq!(catalog.rejection_totals().unwrap().selected_bytes, 3);
    catalog.select_rejections(&folder, false).unwrap();
    assert_eq!(catalog.rejection_totals().unwrap().selected, 0);
}

#[test]
fn paged_rejections_return_the_indexed_observation() {
    let dir = Fixture::new();
    let mut catalog = catalog_with_synthetic_includes(&dir);
    let mut expected = observation(2);
    expected.stamp.changed = Some(21);
    reject_files(&mut catalog, &[observation(1), expected.clone()]);
    catalog.begin_rejections().unwrap();

    let rows = catalog.rejections(1, 1, false).unwrap();
    assert_eq!(rows[0].file, expected);
}

#[test]
fn deleted_distinguishes_drive_limits_from_missing_file_metadata() {
    let dir = Fixture::new();
    let mut catalog = catalog_with_synthetic_includes(&dir);
    let mut portable = observation(1);
    portable.reliable = false;
    let mut incomplete = observation(2);
    incomplete.stamp.modified = None;
    reject_files(&mut catalog, &[portable, incomplete]);
    catalog.begin_rejections().unwrap();
    let rows = catalog.rejections(0, 2, false).unwrap();
    for (row, reason) in rows.iter().zip(["drive ID", "timestamps"]) {
        assert!(row.available);
        let warning = row.rejection.as_ref().unwrap().issue.as_ref().unwrap();
        assert!(warning.starts_with("Available · Trash blocked\n"));
        assert!(warning.contains(reason));
    }
    assert_eq!(catalog.rejection_totals().unwrap().eligible, 0);
}

#[test]
fn select_all_includes_weak_and_unchecked_files_only_for_unmarking() {
    let dir = Fixture::new();
    let mut catalog = catalog_with_synthetic_includes(&dir);
    let mut weak = observation(2);
    weak.reliable = false;
    reject_files(&mut catalog, &[observation(1), weak, observation(3)]);
    let unchecked = catalog.current(3).unwrap().unwrap();
    catalog
        .db
        .execute("DELETE FROM eligible WHERE id=3", [])
        .unwrap();
    catalog.admit_copy(unchecked).unwrap();
    catalog.begin_rejections().unwrap();
    catalog.select_rejections(&Selection::All, true).unwrap();
    let totals = catalog.rejection_totals().unwrap();
    assert_eq!(
        (totals.count, totals.eligible, totals.selected_bytes),
        (3, 1, 1)
    );
    assert_eq!((totals.blocked, totals.blocked_bytes), (2, 5));
    assert!(
        catalog
            .rejections(0, 3, false)
            .unwrap()
            .iter()
            .all(|row| row.selected)
    );
    drop(catalog);
    let reopened = Catalog::open(&dir.database()).unwrap();
    assert_eq!(reopened.counts().unwrap().rejected, 3);
    assert_eq!(reopened.rejection_totals().unwrap().selected, 0);
}

#[test]
fn bulk_unmark_checks_every_saved_path_before_changing_decisions() {
    let dir = Fixture::new();
    let mut catalog = catalog_with_synthetic_includes(&dir);
    reject_files(&mut catalog, &[observation(1), observation(2)]);
    catalog.begin_rejections().unwrap();
    catalog.select_rejections(&Selection::All, true).unwrap();
    let undo = catalog.undo_target().unwrap();
    catalog
        .db
        .execute("UPDATE files SET path=?1 WHERE id=2", [encode(&dir.0)])
        .unwrap();
    assert!(catalog.unmark_selected(2).is_err());
    assert_eq!(catalog.counts().unwrap().rejected, 2);
    assert_eq!(catalog.undo_target().unwrap(), undo);
    assert_eq!(catalog.rejection_totals().unwrap().selected, 2);
    assert_eq!(catalog.saved_selected().unwrap(), 0);
}

#[test]
fn inspection_cannot_follow_a_changed_mark_revision_or_same_revision_rename() {
    let dir = Fixture::new();
    let mut catalog = catalog_with_synthetic_includes(&dir);
    reject_files(
        &mut catalog,
        &[observation(1), observation(2), observation(3)],
    );
    catalog.begin_rejections().unwrap();
    catalog.select_rejections(&Selection::All, true).unwrap();
    let first = catalog.rejections(0, 1, false).unwrap().remove(0);
    catalog
        .db
        .execute_batch(
            "UPDATE files SET path=x'2f62' WHERE id=1;
         UPDATE files SET revision=revision+1 WHERE id=2;
         UPDATE files SET mark=-1 WHERE id=3;",
        )
        .unwrap();
    assert!(catalog.inspection_batch(0, 3).unwrap().is_empty());
    assert!(catalog.next_trash().unwrap().is_none());
    assert!(catalog.reset(first.token, &first.file.path).is_err());
}

#[test]
fn inspection_counts_full_matches_across_the_whole_live_index() {
    let dir = Fixture::new();
    let mut catalog = catalog_with_synthetic_includes(&dir);
    let mut files: Vec<_> = (1..=7).map(observation).collect();
    for file in &mut files {
        file.stamp.size = 5;
    }
    files[4].stamp.object = files[3].stamp.object.clone();
    reject_files(&mut catalog, &files);
    for (id, digest) in [(1, 1), (2, 1), (3, 1), (4, 2), (5, 2), (6, 3)] {
        let job = catalog.pending_file(id).unwrap().unwrap();
        catalog
            .record_fingerprint(
                &job,
                &Fingerprint {
                    sample: [42; 16],
                    digest: Some([digest; 32]),
                },
            )
            .unwrap();
    }
    catalog
        .db
        .execute_batch(
            "UPDATE files SET missing=1 WHERE id=3;
         UPDATE files SET mark=-1 WHERE id=5;
         DELETE FROM eligible WHERE id IN (3,5);",
        )
        .unwrap();
    catalog.begin_rejections().unwrap();
    catalog.select_rejections(&Selection::All, true).unwrap();
    let warnings = catalog.inspect_copies().unwrap();
    assert_eq!(warnings.all_selected, 1);
    assert_eq!(warnings.unhashed, 1);
    let rows = catalog.rejections(0, 10, true).unwrap();
    let evidence = |index: usize| rows[index].rejection.as_ref().unwrap().copies;
    let group = evidence(0).unwrap();
    assert_eq!((group.selected, group.known), (2, 2));
    let link = evidence(2).unwrap();
    assert_eq!((link.selected, link.known, link.outside), (1, 2, 1));
    assert!(link.linked);
    assert_eq!(evidence(3).unwrap().known, 1);
    assert!(evidence(4).is_none());
}

#[test]
fn inspection_omits_excluded_hard_links_but_keeps_other_unavailable_copies() {
    let dir = Fixture::new();
    let excluded = dir.0.join("private");
    let unchecked = dir.0.join("unchecked");
    fs::create_dir(&excluded).unwrap();
    let root = Volume::read(&dir.0)
        .unwrap()
        .observe(&dir.0, &fs::metadata(&dir.0).unwrap())
        .unwrap();
    let mut files = [observation(1), observation(2), observation(3)];
    for (file, relative) in
        files
            .iter_mut()
            .zip(["chosen.jpg", "private/link.jpg", "unchecked/copy.jpg"])
    {
        file.path = dir.0.join(relative);
        file.relative = root.relative.join(relative);
        file.volume.clone_from(&root.volume);
        file.stamp.size = 5;
    }
    // The hidden link was indexed under a previous mount point.
    let old = dir.0.join("old/private");
    files[1].path = old.join("link.jpg");
    files[0].stamp.links = Some(2);
    files[1].stamp = files[0].stamp.clone();
    let mut catalog = Catalog::open(&dir.database()).unwrap();
    catalog.add(std::slice::from_ref(&dir.0), false).unwrap();
    reject_files(&mut catalog, &files);
    let fingerprint = Fingerprint {
        sample: [1; 16],
        digest: Some([2; 32]),
    };
    for id in 1..=3 {
        let item = catalog.pending_file(id).unwrap().unwrap();
        assert_eq!(
            catalog.record_fingerprint(&item, &fingerprint).unwrap(),
            HashUpdate::Recorded
        );
    }
    catalog.withdraw(&old).unwrap();
    catalog.withdraw(&unchecked).unwrap();
    let evidence = |catalog: &mut Catalog| {
        catalog.begin_rejections().unwrap();
        catalog.select_rejections(&Selection::All, true).unwrap();
        catalog.inspect_copies().unwrap();
        let rows = catalog.rejections(0, 3, true).unwrap();
        let copies = rows[0].rejection.as_ref().unwrap().copies.unwrap();
        (copies.selected, copies.known, copies.outside, copies.linked)
    };

    assert_eq!(evidence(&mut catalog), (1, 3, 2, true));
    catalog.add(&[excluded], true).unwrap();
    assert_eq!(evidence(&mut catalog), (1, 2, 1, false));
    let source = catalog
        .sources()
        .unwrap()
        .into_iter()
        .find(|source| source.exclude)
        .unwrap();
    catalog.remove(source.id).unwrap();
    assert_eq!(evidence(&mut catalog), (1, 3, 2, true));
}

fn reject_files(catalog: &mut Catalog, files: &[Observation]) {
    catalog.merge(files).unwrap();
    for id in 1..=i64::try_from(files.len()).unwrap() {
        let token = catalog.current(id).unwrap().unwrap();
        catalog.change(token, Some(Decision::Delete)).unwrap();
    }
}

#[test]
fn trash_total_migration_never_guesses_why_files_are_missing() {
    let dir = Fixture::new();
    let db = Connection::open(dir.database()).unwrap();
    for migration in [
        include_str!("schema.sql"),
        include_str!("fingerprints.sql"),
        include_str!("trash.sql"),
        include_str!("grid.sql"),
        include_str!("session.sql"),
        include_str!("sound.sql"),
        include_str!("volume.sql"),
    ] {
        db.execute_batch(migration).unwrap();
    }
    db.execute_batch("UPDATE settings SET volume=34.5;")
        .unwrap();
    let file = observation(1);
    seed_include(
        &db,
        &file.volume,
        Path::new("trip"),
        file.path.parent().unwrap(),
    );
    db.execute(
        "INSERT INTO files(volume,relative,path,reliable,size,missing)
         VALUES(?1,?2,?3,1,777,1)",
        params![file.volume, encode(&file.relative), encode(&file.path)],
    )
    .unwrap();
    drop(db);
    let catalog = Catalog::open(&dir.database()).unwrap();
    assert_eq!(catalog.trashed_bytes().unwrap(), 0);
    assert!((catalog.volume().unwrap() - 34.5).abs() < f64::EPSILON);
}

#[test]
fn volume_migration_preserves_the_sound_preference() {
    let dir = Fixture::new();
    let db = Connection::open(dir.database()).unwrap();
    for migration in [
        include_str!("schema.sql"),
        include_str!("fingerprints.sql"),
        include_str!("trash.sql"),
        include_str!("grid.sql"),
        include_str!("session.sql"),
        include_str!("sound.sql"),
    ] {
        db.execute_batch(migration).unwrap();
    }
    db.execute_batch("UPDATE settings SET sound_enabled=1")
        .unwrap();
    drop(db);
    let catalog = Catalog::open(&dir.database()).unwrap();
    assert!(catalog.sound_enabled().unwrap());
    assert!((catalog.volume().unwrap() - 100.0).abs() < f64::EPSILON);
}

#[test]
fn sound_migration_keeps_the_saved_session_muted_by_default() {
    let dir = Fixture::new();
    let db = Connection::open(dir.database()).unwrap();
    for migration in [
        include_str!("schema.sql"),
        include_str!("fingerprints.sql"),
        include_str!("trash.sql"),
        include_str!("grid.sql"),
        include_str!("session.sql"),
    ] {
        db.execute_batch(migration).unwrap();
    }
    db.execute_batch("UPDATE settings SET tab='kept',maximum=5000000,grid_view=1,playhead=12.5")
        .unwrap();
    drop(db);
    let catalog = Catalog::open(&dir.database()).unwrap();
    assert!(!catalog.sound_enabled().unwrap());
    assert_eq!(catalog.saved_tab().unwrap().as_deref(), Some("kept"));
    assert_eq!(catalog.filters().unwrap().maximum_mb(), "5");
    assert!(catalog.grid_view().unwrap());
    let seconds: f64 = catalog
        .db
        .query_row("SELECT playhead FROM settings", [], |row| row.get(0))
        .unwrap();
    assert!((seconds - 12.5).abs() < f64::EPSILON);
}

#[test]
fn session_migration_preserves_layout_and_sort_and_distinguishes_zero_from_blank() {
    let dir = Fixture::new();
    let db = Connection::open(dir.database()).unwrap();
    db.execute_batch(include_str!("schema.sql")).unwrap();
    db.execute_batch(include_str!("fingerprints.sql")).unwrap();
    db.execute_batch(include_str!("trash.sql")).unwrap();
    db.execute_batch(include_str!("grid.sql")).unwrap();
    db.execute_batch("UPDATE settings SET ordering='path',grid_view=1")
        .unwrap();
    drop(db);
    let catalog = Catalog::open(&dir.database()).unwrap();
    assert!(catalog.grid_view().unwrap());
    assert_eq!(catalog.sort().unwrap(), Sort::Path);
    assert_eq!(catalog.saved_tab().unwrap(), None);
    assert_eq!(catalog.filters().unwrap(), ReviewFilters::default());
    let filters = ReviewFilters::parse(Some(MediaKind::Image), "0", "7.001", true).unwrap();
    catalog.set_filters(filters).unwrap();
    drop(catalog);
    let catalog = Catalog::open(&dir.database()).unwrap();
    assert_eq!(catalog.filters().unwrap(), filters);
    catalog.set_filters(ReviewFilters::default()).unwrap();
    drop(catalog);
    assert_eq!(
        Catalog::open(&dir.database()).unwrap().filters().unwrap(),
        ReviewFilters::default()
    );
}

#[test]
fn grid_migration_defaults_to_list_and_preserves_version_three_settings() {
    let dir = Fixture::new();
    let db = Connection::open(dir.database()).unwrap();
    db.execute_batch(include_str!("schema.sql")).unwrap();
    db.execute_batch(include_str!("fingerprints.sql")).unwrap();
    db.execute_batch(include_str!("trash.sql")).unwrap();
    db.execute_batch("UPDATE settings SET ordering='path',hashing_paused=1")
        .unwrap();
    drop(db);
    let catalog = Catalog::open(&dir.database()).unwrap();
    assert!(!catalog.grid_view().unwrap());
    assert_eq!(catalog.sort().unwrap(), Sort::Path);
    assert!(catalog.hashing_paused().unwrap());
}

#[test]
fn trash_migration_preserves_version_two_decisions_and_pause_setting() {
    let dir = Fixture::new();
    let db = Connection::open(dir.database()).unwrap();
    db.execute_batch(include_str!("schema.sql")).unwrap();
    db.execute_batch(include_str!("fingerprints.sql")).unwrap();
    db.execute_batch("UPDATE settings SET hashing_paused=1;")
        .unwrap();
    let file = observation(1);
    seed_include(
        &db,
        &file.volume,
        Path::new("trip"),
        file.path.parent().unwrap(),
    );
    db.execute(
        "INSERT INTO files(volume,relative,path,reliable,size,mark,digest)
         VALUES(?1,?2,?3,1,5,-2,zeroblob(32));",
        params![file.volume, encode(&file.relative), encode(&file.path)],
    )
    .unwrap();
    drop(db);
    let mut catalog = Catalog::open(&dir.database()).unwrap();
    assert!(catalog.hashing_paused().unwrap());
    assert_eq!(catalog.hash_totals().unwrap().files, (1, 1));
    catalog.begin_rejections().unwrap();
    let rows = catalog.rejections(0, 1, false).unwrap();
    assert!(rows[0].rejection.as_ref().unwrap().failure.is_none());
}

#[test]
fn trash_recovery_retires_only_the_interrupted_decision() {
    let dir = Fixture::new();
    let files = [observation(1), observation(2), observation(3)];
    let mut catalog = catalog_with_synthetic_includes(&dir);
    reject_files(&mut catalog, &files);
    catalog.begin_rejections().unwrap();
    catalog.select_rejections(&Selection::All, true).unwrap();
    let failed = catalog.next_trash().unwrap().unwrap().item;
    catalog.trash_failed(&failed, "Drive is read-only").unwrap();
    let interrupted = catalog.next_trash().unwrap().unwrap().item;
    let hash = Fingerprint {
        sample: [1; 16],
        digest: Some([2; 32]),
    };
    assert_eq!(
        catalog.record_fingerprint(&interrupted, &hash).unwrap(),
        HashUpdate::Recorded
    );
    drop(catalog);

    let mut catalog = Catalog::open(&dir.database()).unwrap();
    assert_eq!(
        catalog.interrupted_trash.as_ref(),
        Some(&interrupted.file.path)
    );
    catalog.merge(&files).unwrap();
    assert_eq!(catalog.hash_totals().unwrap().files, (0, 3));
    let fresh = catalog.current(interrupted.token.id).unwrap().unwrap();
    assert_ne!(fresh.revision, interrupted.token.revision);
    assert_eq!(fresh.decision(), None);
    assert_eq!(catalog.undo_target().unwrap().unwrap().id, 3);
    catalog.begin_rejections().unwrap();
    let rows = catalog.rejections(0, 3, false).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0].rejection.as_ref().unwrap().failure.as_deref(),
        Some("Drive is read-only")
    );
    assert!(rows[1].rejection.as_ref().unwrap().failure.is_none());
    assert!(catalog.next_trash().unwrap().is_none());
    catalog.reset(failed.token, &failed.file.path).unwrap();
    let reset = catalog.current(failed.token.id).unwrap().unwrap();
    catalog.change(reset, Some(Decision::Delete)).unwrap();
    catalog.begin_rejections().unwrap();
    let rows = catalog.rejections(0, 1, false).unwrap();
    assert!(rows[0].rejection.as_ref().unwrap().failure.is_none());
    drop(catalog);
    assert!(
        Catalog::open(&dir.database())
            .unwrap()
            .interrupted_trash
            .is_none()
    );
}

#[test]
fn trash_total_counts_only_success_and_survives_reopening() {
    let dir = Fixture::new();
    let mut catalog = catalog_with_synthetic_includes(&dir);
    reject_files(
        &mut catalog,
        &[observation(7), observation(8), observation(9)],
    );
    catalog.begin_rejections().unwrap();
    catalog.select_rejections(&Selection::All, true).unwrap();
    assert_eq!(catalog.trashed_bytes().unwrap(), 0);
    let first = catalog.next_trash().unwrap().unwrap().item;
    catalog.trash_succeeded(&first).unwrap();
    assert!(catalog.trash_succeeded(&first).is_err());
    let second = catalog.next_trash().unwrap().unwrap().item;
    catalog.trash_failed(&second, "unavailable").unwrap();
    let _interrupted = catalog.next_trash().unwrap().unwrap().item;
    drop(catalog);
    let mut catalog = Catalog::open(&dir.database()).unwrap();
    assert_eq!(catalog.trashed_bytes().unwrap(), first.file.stamp.size);
    // A name alone cannot identify a file moved before hashing.
    catalog.merge(&[first.file]).unwrap();
    let restored = catalog.pending_file(first.token.id).unwrap().unwrap();
    let hash = Fingerprint {
        sample: [1; 16],
        digest: Some([2; 32]),
    };
    catalog.record_fingerprint(&restored, &hash).unwrap();
    assert_eq!(catalog.trashed_bytes().unwrap(), restored.file.stamp.size);
}

#[test]
fn trash_total_deducts_a_matching_restore_once_after_full_hashing() {
    let dir = Fixture::new();
    let mut catalog = catalog_with_synthetic_includes(&dir);
    let file = observation(37);
    reject_files(&mut catalog, std::slice::from_ref(&file));
    let full = Fingerprint {
        sample: [1; 16],
        digest: Some([2; 32]),
    };
    let original = catalog.pending_file(1).unwrap().unwrap();
    catalog.record_fingerprint(&original, &full).unwrap();
    catalog.begin_rejections().unwrap();
    catalog.select_rejections(&Selection::All, true).unwrap();
    let moved = catalog.next_trash().unwrap().unwrap();
    assert_eq!(moved.digest, None);
    catalog.trash_succeeded(&moved.item).unwrap();
    drop(catalog);

    let mut catalog = Catalog::open(&dir.database()).unwrap();
    let mut elsewhere = file.clone();
    elsewhere.relative.set_extension("jpg");
    elsewhere.path.set_extension("jpg");
    let mut other_drive = file.clone();
    other_drive.volume = "drive B".into();
    catalog.merge(&[elsewhere, other_drive, file]).unwrap();
    for id in [2, 3] {
        let copy = catalog.pending_file(id).unwrap().unwrap();
        assert_eq!(
            catalog.record_fingerprint(&copy, &full).unwrap(),
            HashUpdate::Recorded
        );
    }
    assert_eq!(
        catalog.record_fingerprint(&original, &full).unwrap(),
        HashUpdate::Stale
    );
    let restored = catalog.pending_file(1).unwrap().unwrap();
    for digest in [None, Some([3; 32])] {
        let hash = Fingerprint {
            sample: full.sample,
            digest,
        };
        assert_eq!(
            catalog.record_fingerprint(&restored, &hash).unwrap(),
            HashUpdate::Recorded
        );
        assert_eq!(catalog.trashed_bytes().unwrap(), 37);
    }
    for _ in 0..2 {
        catalog.invalidate_fingerprint(restored.token).unwrap();
        assert_eq!(
            catalog.record_fingerprint(&restored, &full).unwrap(),
            HashUpdate::Recorded
        );
        assert_eq!(catalog.trashed_bytes().unwrap(), 0);
    }
}

#[test]
fn trash_recording_error_rolls_back_to_an_unfinished_attempt() {
    let dir = Fixture::new();
    let mut catalog = catalog_with_synthetic_includes(&dir);
    reject_files(&mut catalog, &[observation(1), observation(2)]);
    catalog.begin_rejections().unwrap();
    catalog.select_rejections(&Selection::All, true).unwrap();
    let item = catalog.next_trash().unwrap().unwrap().item;
    catalog
        .db
        .execute_batch(
            "CREATE TEMP TRIGGER fail_update BEFORE UPDATE OF missing ON files BEGIN
         SELECT RAISE(ABORT, 'simulated write error'); END;",
        )
        .unwrap();
    assert!(catalog.trash_succeeded(&item).is_err());
    assert_eq!(catalog.trashed_bytes().unwrap(), 0);
    drop(catalog);
    let catalog = Catalog::open(&dir.database()).unwrap();
    assert_eq!(catalog.interrupted_trash, Some(item.file.path));
    assert_eq!(catalog.counts().unwrap().rejected, 1);
    assert_eq!(
        catalog.saved(Decision::Delete, 0, 1).unwrap()[0].token.id,
        2
    );
}

#[test]
fn trash_success_retires_preview_undo_and_hash_work_until_a_fresh_restore() {
    let dir = Fixture::new();
    let mut catalog = catalog_with_synthetic_includes(&dir);
    reject_files(&mut catalog, &[observation(1), observation(2)]);
    catalog.begin_rejections().unwrap();
    let row = catalog.rejections(1, 1, false).unwrap().remove(0);
    catalog
        .select_rejections(&Selection::File(row.token, row.file.path), true)
        .unwrap();
    let item = catalog.next_trash().unwrap().unwrap().item;
    assert_eq!(item.token, row.token);
    assert_eq!(
        catalog.library_progress().unwrap(),
        LibraryProgress {
            total: 2,
            total_bytes: 3,
            remaining_bytes: 0,
            treated: 2,
            skipped: 0
        }
    );
    catalog.trash_succeeded(&item).unwrap();
    assert_eq!(
        catalog.library_progress().unwrap(),
        LibraryProgress {
            total: 1,
            total_bytes: 1,
            remaining_bytes: 0,
            treated: 1,
            skipped: 0
        }
    );
    assert!(catalog.next_trash().unwrap().is_none());
    assert!(catalog.lookup(item.token).unwrap().is_none());
    assert_eq!(catalog.rejection_totals().unwrap().count, 1);
    assert_eq!(catalog.undo_target().unwrap().unwrap().id, 1);
    assert_eq!(catalog.hash_totals().unwrap().files, (0, 1));
    let hash = Fingerprint {
        sample: [1; 16],
        digest: Some([2; 32]),
    };
    assert_eq!(
        catalog.record_fingerprint(&item, &hash).unwrap(),
        HashUpdate::Stale
    );
    catalog.merge(&[item.file]).unwrap();
    let restored = catalog.current(item.token.id).unwrap().unwrap();
    assert_ne!(restored.revision, item.token.revision);
    assert_eq!(restored.decision(), None);
    assert_eq!(catalog.undo_target().unwrap().unwrap().id, 1);
}

#[test]
fn version_one_preserves_actions_when_enabling_fingerprints() {
    let dir = Fixture::new();
    let db = Connection::open(dir.database()).unwrap();
    db.execute_batch(include_str!("schema.sql")).unwrap();
    let file = observation(1);
    seed_include(
        &db,
        &file.volume,
        Path::new("trip"),
        file.path.parent().unwrap(),
    );
    db.execute(
        "INSERT INTO files(volume,relative,path,reliable,size,mark)
         VALUES(?1,?2,?3,1,5,1);",
        params![file.volume, encode(&file.relative), encode(&file.path)],
    )
    .unwrap();
    db.execute_batch("INSERT INTO actions(file,revision,before_mark,after_mark) VALUES(1,1,0,1);")
        .unwrap();
    drop(db);
    let catalog = Catalog::open(&dir.database()).unwrap();
    assert_eq!(catalog.hash_totals().unwrap().files, (0, 1));
    assert_eq!(catalog.pending(0).unwrap(), [1]);
    let pending = catalog.pending_file(1).unwrap().unwrap();
    assert_eq!(pending.token.decision(), Some(Decision::Skip));
    catalog.pin(pending.token, &pending.file.path).unwrap();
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
    let mut catalog = catalog_with_synthetic_includes(&dir);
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
        assert_eq!(
            catalog.record_fingerprint(job, &partial).unwrap(),
            HashUpdate::Recorded
        );
    }
    assert_eq!(catalog.sample_peer(1).unwrap(), Some(2));
    catalog
        .set_filters(ReviewFilters::parse(None, "", "", true).unwrap())
        .unwrap();
    assert_eq!(catalog.counts().unwrap().remaining, 0);
    assert!(catalog.copy_group(first.token).unwrap().is_none());
    for (job, digest) in [(&first, [3; 32]), (&second, [5; 32])] {
        assert_eq!(
            catalog
                .record_fingerprint(
                    job,
                    &Fingerprint {
                        sample: partial.sample,
                        digest: Some(digest)
                    }
                )
                .unwrap(),
            HashUpdate::Recorded
        );
    }
    assert!(catalog.copy_group(first.token).unwrap().is_none());
    assert_eq!(catalog.hash_totals().unwrap().files, (2, 2));
    assert_eq!(catalog.counts().unwrap().remaining, 0);
}

#[test]
fn an_offline_match_survives_reopening_and_an_intervening_decision() {
    let dir = Fixture::new();
    let mut catalog = catalog_with_synthetic_includes(&dir);
    let a = observation(1);
    catalog.merge(std::slice::from_ref(&a)).unwrap();
    let first = catalog.pending_file(1).unwrap().unwrap();
    catalog.change(first.token, Some(Decision::Keep)).unwrap();
    let hash = Fingerprint {
        sample: [1; 16],
        digest: Some([2; 32]),
    };
    assert_eq!(
        catalog.record_fingerprint(&first, &hash).unwrap(),
        HashUpdate::Recorded
    );
    drop(catalog);
    let mut catalog = Catalog::open(&dir.database()).unwrap();
    let mut b = a;
    b.volume = "drive B".into();
    b.path.set_extension("JPG");
    catalog.merge(&[b]).unwrap();
    let filters = ReviewFilters::parse(Some(MediaKind::Image), ".000001", ".000001", true).unwrap();
    catalog.set_filters(filters).unwrap();
    let second = catalog.pending_file(2).unwrap().unwrap();
    assert_eq!(
        catalog.record_fingerprint(&second, &hash).unwrap(),
        HashUpdate::Recorded
    );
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
    assert_eq!(catalog.counts().unwrap().remaining, 0);
}

#[test]
fn replacement_loses_completed_evidence_and_rejects_late_results() {
    let dir = Fixture::new();
    let mut catalog = catalog_with_synthetic_includes(&dir);
    let mut file = observation(1);
    catalog.merge(std::slice::from_ref(&file)).unwrap();
    let old = catalog.pending_file(1).unwrap().unwrap();
    let hash = Fingerprint {
        sample: [3; 16],
        digest: Some([2; 32]),
    };
    catalog.record_fingerprint(&old, &hash).unwrap();
    catalog.merge(std::slice::from_ref(&file)).unwrap();
    assert_eq!(catalog.hash_totals().unwrap().files, (1, 1));
    file.stamp.object = Some(vec![42]);
    catalog.merge(&[file]).unwrap();
    assert_eq!(catalog.hash_totals().unwrap().files, (0, 1));
    assert_eq!(
        catalog.record_fingerprint(&old, &hash).unwrap(),
        HashUpdate::Stale
    );
    let replacement = catalog.pending_file(1).unwrap().unwrap();
    assert_ne!(replacement.token.revision, old.token.revision);
}

#[test]
fn missing_album_does_not_cross_a_drive_or_source_boundary() {
    let dir = Fixture::new();
    let album = dir.0.join("album");
    let file = album.join("day/photo.jpg");
    let volume = Volume::read(&dir.0).unwrap();
    assert!(!missing_under_root(&file, &dir.0, "offline drive"));
    assert!(!missing_under_root(&file, &album, &volume.key));
}

#[cfg(unix)]
#[test]
fn missing_album_cannot_be_confirmed_through_a_link() {
    let dir = Fixture::new();
    let album = dir.0.join("album");
    std::os::unix::fs::symlink(&dir.0, &album).unwrap();
    let volume = Volume::read(&dir.0).unwrap();
    assert!(!missing_under_root(
        &album.join("day/photo.jpg"),
        &dir.0,
        &volume.key
    ));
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
    let mut catalog = catalog_with_synthetic_includes(&dir);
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
    let mut catalog = catalog_with_synthetic_includes(&dir);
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
fn an_include_follows_remounts_and_nested_drives_without_covering_a_replacement() {
    let dir = Fixture::new();
    let mut catalog = Catalog::open(&dir.database()).unwrap();
    let included = Path::new("/drive").join("trip");
    seed_include(&catalog.db, "drive A", Path::new("trip"), &included);
    load_folder_rules(&catalog.db).unwrap();

    let mut remounted = observation(1);
    remounted.path = Path::new("/remounted").join(&remounted.relative);
    let mut replacement = observation(2);
    replacement.volume = "drive B".into();
    let mut nested = observation(3);
    nested.volume = "another drive".into();
    nested.relative = PathBuf::from("3.mp4");
    nested.path = included.join("nested").join(&nested.relative);
    let mut sibling = observation(4);
    sibling.relative = Path::new("trip 2").join("4.mp4");
    sibling.path = Path::new("/drive").join(&sibling.relative);
    catalog
        .merge(&[remounted, replacement, nested, sibling])
        .unwrap();

    assert!(catalog.pending_file(1).unwrap().is_some());
    assert!(catalog.pending_file(2).unwrap().is_none());
    assert!(catalog.pending_file(3).unwrap().is_some());
    assert!(catalog.pending_file(4).unwrap().is_none());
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
fn maximum_speed_migration_preserves_fast_and_pause() {
    let dir = Fixture::new();
    let catalog = Catalog::open(&dir.database()).unwrap();
    catalog.pause_hashing(true).unwrap();
    catalog
        .db
        .execute_batch(
            "DROP INDEX folder_batch;
         ALTER TABLE actions DROP COLUMN folder_batch;
         DROP INDEX saved_folders;
         ALTER TABLE files DROP COLUMN parent_bytes;
         DROP TABLE move_candidates;
         ALTER TABLE settings RENAME COLUMN hash_speed TO fast_hashing;
         UPDATE settings SET fast_hashing=1;
         PRAGMA user_version=10;",
        )
        .unwrap();
    drop(catalog);
    let reopened = Catalog::open(&dir.database()).unwrap();
    assert_eq!(reopened.hash_speed().unwrap(), HashSpeed::Fast);
    assert!(reopened.hashing_paused().unwrap());
}

#[test]
fn saved_folders_migration_groups_offline_paths_by_parent_before_filename() {
    let dir = Fixture::new();
    let mut catalog = catalog_with_synthetic_includes(&dir);
    for (id, name) in (1..).zip(["mid-été/1.jpg", "z.jpg", "a.jpg"]) {
        let mut file = observation(id);
        file.relative = Path::new("trip").join(name);
        file.path = Path::new("/drive").join(&file.relative);
        catalog.merge(&[file]).unwrap();
        let token = catalog
            .current(i64::try_from(id).unwrap())
            .unwrap()
            .unwrap();
        catalog.change(token, Some(Decision::Keep)).unwrap();
    }
    catalog
        .db
        .execute_batch(
            "DROP INDEX folder_batch;
         ALTER TABLE actions DROP COLUMN folder_batch;
         DROP INDEX saved_folders;
         ALTER TABLE files DROP COLUMN parent_bytes;
         PRAGMA user_version=12;",
        )
        .unwrap();
    drop(catalog);
    let catalog = Catalog::open(&dir.database()).unwrap();
    let rows = catalog.saved(Decision::Keep, 0, 3).unwrap();
    assert!(rows.iter().all(|row| !row.available));
    assert_eq!(
        rows.iter().map(|row| row.token.id).collect::<Vec<_>>(),
        [3, 2, 1]
    );
}

#[test]
fn folder_decision_migration_keeps_earlier_actions_independent() {
    let dir = Fixture::new();
    let (mut catalog, files) = folder_catalog(&dir);
    for id in [1, 2] {
        let item = catalog.current(id).unwrap().unwrap();
        catalog.decide(item, Decision::Keep).unwrap();
    }
    catalog
        .db
        .execute_batch(
            "DROP INDEX folder_batch;
         ALTER TABLE actions DROP COLUMN folder_batch;
         PRAGMA user_version=13;",
        )
        .unwrap();
    drop(catalog);

    let mut reopened = Catalog::open(&dir.database()).unwrap();
    reopened.merge(&files).unwrap();
    let last = reopened.undo_target().unwrap().unwrap();
    assert_eq!(last.id, 2);
    reopened.undo(last).unwrap();
    assert_eq!(reopened.undo_target().unwrap().unwrap().id, 1);
    assert_eq!(reopened.saved(Decision::Keep, 0, 3).unwrap().len(), 1);
}

#[test]
fn folder_delete_undo_survives_reopening_between_individual_actions() {
    let dir = Fixture::new();
    let (mut catalog, files) = folder_catalog(&dir);
    let first = catalog.current(1).unwrap().unwrap();
    let outside = catalog.current(3).unwrap().unwrap();
    catalog.decide(outside, Decision::Skip).unwrap();
    let skipped = catalog.current(3).unwrap().unwrap();
    let batch = catalog
        .prepare_folder(first, Decision::Delete, true)
        .unwrap();
    assert_eq!(batch.files.len(), 2);
    catalog.decide_folder(&batch).unwrap();
    catalog.decide(skipped, Decision::Keep).unwrap();
    drop(catalog);

    let mut reopened = Catalog::open(&dir.database()).unwrap();
    reopened.merge(&files).unwrap();
    assert_eq!(reopened.saved(Decision::Delete, 0, 3).unwrap().len(), 2);
    let last = reopened.undo_target().unwrap().unwrap();
    assert_eq!(reopened.undo(last).unwrap(), skipped);
    let target = reopened.undo_target().unwrap().unwrap();
    assert_eq!(target.id, first.id);
    assert_eq!(reopened.undo(target).unwrap(), first);
    assert!(reopened.saved(Decision::Delete, 0, 3).unwrap().is_empty());
    assert_eq!(reopened.undo_target().unwrap(), Some(skipped));
    for file in files {
        assert_eq!(Observation::read(&file.path).unwrap(), file);
    }
}

#[test]
fn folder_undo_never_restores_a_partial_batch_when_a_member_disappears() {
    let dir = Fixture::new();
    let (mut catalog, files) = folder_catalog(&dir);
    let outside = catalog.current(3).unwrap().unwrap();
    catalog.decide(outside, Decision::Keep).unwrap();
    let previous = catalog.undo_target().unwrap();
    let origin = catalog.current(1).unwrap().unwrap();
    let batch = catalog
        .prepare_folder(origin, Decision::Keep, false)
        .unwrap();
    catalog.decide_folder(&batch).unwrap();
    let target = catalog.undo_target().unwrap().unwrap();
    fs::remove_file(&files[1].path).unwrap();
    assert!(catalog.undo(target).is_err());
    assert_eq!(catalog.saved(Decision::Keep, 0, 3).unwrap().len(), 3);
    assert_eq!(catalog.undo_target().unwrap(), previous);
}

fn folder_catalog(dir: &Fixture) -> (Catalog, [Observation; 3]) {
    let mut catalog = Catalog::open(&dir.database()).unwrap();
    catalog.add(std::slice::from_ref(&dir.0), false).unwrap();
    let files = ["Trip/a.jpg", "Trip/b.jpg", "Trip 2/c.jpg"].map(|name| {
        let path = dir.0.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, name).unwrap();
        Observation::read(&path).unwrap()
    });
    catalog.merge(&files).unwrap();
    (catalog, files)
}

#[test]
fn newer_schemas_are_left_alone() {
    let dir = Fixture::new();
    let db = Connection::open(dir.database()).unwrap();
    db.execute_batch("PRAGMA user_version=15").unwrap();
    assert!(Catalog::open(&dir.database()).is_err());
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        15
    );
}

#[test]
fn actions_survive_reopening_and_offline_sources() {
    let dir = Fixture::new();
    let mut catalog = catalog_with_synthetic_includes(&dir);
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
    assert!(!reopened.saved(Decision::Keep, 0, 1).unwrap()[0].available);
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
fn a_kept_row_returns_the_indexed_observation() {
    let dir = Fixture::new();
    let mut catalog = catalog_with_synthetic_includes(&dir);
    let mut expected = observation(1);
    expected.stamp.changed = Some(21);
    catalog.merge(std::slice::from_ref(&expected)).unwrap();
    let token = catalog.current(1).unwrap().unwrap();
    catalog.change(token, Some(Decision::Keep)).unwrap();

    let rows = catalog.saved(Decision::Keep, 0, 1).unwrap();
    assert_eq!(rows[0].file, expected);
}

#[test]
fn failed_write_rolls_back_both_the_action_and_the_queue() {
    let dir = Fixture::new();
    let mut catalog = catalog_with_synthetic_includes(&dir);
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
fn portable_drive_keeps_exact_matches_and_pins_the_digest_for_trash() {
    let dir = Fixture::new();
    let mut catalog = Catalog::open(&dir.database()).unwrap();
    let mut files: Vec<_> = (1..=4).map(observation).collect();
    for file in &mut files {
        file.volume = "macos:portable".into();
        file.reliable = false;
    }
    seed_include(
        &catalog.db,
        &files[0].volume,
        Path::new("trip"),
        Path::new("/drive").join("trip").as_path(),
    );
    load_folder_rules(&catalog.db).unwrap();
    catalog.merge(&files).unwrap();
    for (id, decision) in (1..).zip([Decision::Keep, Decision::Skip, Decision::Delete]) {
        let item = catalog.pending_file(id).unwrap().unwrap();
        catalog
            .record_fingerprint(
                &item,
                &Fingerprint {
                    sample: [1; 16],
                    digest: Some([2; 32]),
                },
            )
            .unwrap();
        catalog.change(item.token, Some(decision)).unwrap();
    }
    let pending = catalog.current(4).unwrap().unwrap();
    drop(catalog);

    let mut catalog = Catalog::open(&dir.database()).unwrap();
    catalog.merge(&files).unwrap();
    assert_eq!(catalog.current(4).unwrap(), Some(pending));
    assert_eq!(catalog.hash_totals().unwrap().files, (3, 4));
    let counts = catalog.counts().unwrap();
    assert_eq!((counts.kept, counts.skipped, counts.rejected), (1, 1, 1));
    catalog.begin_rejections().unwrap();
    catalog.select_rejections(&Selection::All, true).unwrap();
    let batch = catalog.inspection_batch(0, 10).unwrap();
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0].file, files[2]);
    let target = catalog.next_trash().unwrap().unwrap();
    assert_eq!(target.item.token, batch[0].token);
    assert_eq!(target.digest, Some([2; 32]));
}

#[test]
fn completing_a_portable_hash_unblocks_trash_without_deselecting_the_file() {
    for sampled in [false, true] {
        let dir = Fixture::new();
        let mut catalog = portable_rejection(&dir, observation(1));
        let job = catalog.pending_file(1).unwrap().unwrap();
        let sample = Fingerprint {
            sample: [1; 16],
            digest: None,
        };
        if sampled {
            catalog.record_fingerprint(&job, &sample).unwrap();
        }
        catalog.begin_rejections().unwrap();
        catalog.select_rejections(&Selection::All, true).unwrap();
        let totals = catalog.rejection_totals().unwrap();
        assert_eq!(
            (totals.eligible, totals.selected, totals.blocked),
            (0, 0, 1)
        );
        assert!(catalog.inspection_batch(0, 1).unwrap().is_empty());
        assert!(catalog.next_trash().unwrap().is_none());

        let full = Fingerprint {
            digest: Some([2; 32]),
            ..sample
        };
        assert_eq!(
            catalog.record_fingerprint(&job, &full).unwrap(),
            HashUpdate::TrashReady
        );
        let totals = catalog.rejection_totals().unwrap();
        assert_eq!(
            (totals.eligible, totals.selected, totals.blocked),
            (1, 1, 0)
        );
        let target = catalog.next_trash().unwrap().unwrap();
        assert_eq!(target.item.token, job.token);
        assert_eq!(target.digest, full.digest);
    }
}

#[test]
fn changing_the_pinned_portable_digest_prevents_inspection_and_trash() {
    let dir = Fixture::new();
    let mut catalog = portable_rejection(&dir, observation(1));
    let job = catalog.pending_file(1).unwrap().unwrap();
    let full = Fingerprint {
        sample: [1; 16],
        digest: Some([2; 32]),
    };
    catalog.record_fingerprint(&job, &full).unwrap();
    catalog.begin_rejections().unwrap();
    catalog.select_rejections(&Selection::All, true).unwrap();
    assert_eq!(catalog.inspection_batch(0, 1).unwrap().len(), 1);

    catalog
        .db
        .execute("UPDATE files SET digest=?1 WHERE id=1", params![[3_u8; 32]])
        .unwrap();
    assert!(catalog.inspection_batch(0, 10).unwrap().is_empty());
    assert!(catalog.next_trash().unwrap().is_none());
}

#[test]
fn inspection_cannot_promise_a_portable_copy_is_safe_without_a_fresh_hash() {
    let dir = Fixture::new();
    let mut catalog = portable_rejection(&dir, observation(1));
    let mut peer = observation(2);
    peer.volume = "macos:portable".into();
    peer.reliable = false;
    peer.stamp.size = 1;
    catalog.merge(&[peer]).unwrap();
    for id in 1..=2 {
        let job = catalog.pending_file(id).unwrap().unwrap();
        let hash = Fingerprint {
            sample: [1; 16],
            digest: Some([2; 32]),
        };
        catalog.record_fingerprint(&job, &hash).unwrap();
    }
    catalog.begin_rejections().unwrap();
    catalog.select_rejections(&Selection::All, true).unwrap();
    assert_eq!(catalog.inspect_copies().unwrap().unverified, 1);
    assert!(catalog.retained_copy(0, 0).unwrap().is_none());
}

#[test]
fn a_full_digest_does_not_unblock_portable_trash_without_complete_metadata() {
    let dir = Fixture::new();
    let mut file = observation(1);
    file.stamp.created = None;
    let mut catalog = portable_rejection(&dir, file);
    let job = catalog.pending_file(1).unwrap().unwrap();
    let full = Fingerprint {
        sample: [1; 16],
        digest: Some([2; 32]),
    };
    catalog.record_fingerprint(&job, &full).unwrap();
    catalog.begin_rejections().unwrap();
    catalog.select_rejections(&Selection::All, true).unwrap();
    let totals = catalog.rejection_totals().unwrap();
    assert_eq!(
        (totals.eligible, totals.selected, totals.blocked),
        (0, 0, 1)
    );
    assert!(catalog.inspection_batch(0, 1).unwrap().is_empty());
    assert!(catalog.next_trash().unwrap().is_none());
}

fn portable_rejection(dir: &Fixture, mut file: Observation) -> Catalog {
    let mut catalog = Catalog::open(&dir.database()).unwrap();
    file.volume = "macos:portable".into();
    file.reliable = false;
    seed_include(
        &catalog.db,
        &file.volume,
        Path::new("trip"),
        file.path.parent().unwrap(),
    );
    load_folder_rules(&catalog.db).unwrap();
    reject_files(&mut catalog, &[file]);
    catalog
}

#[test]
fn portable_drive_resets_marks_for_incomplete_or_changed_evidence() {
    let dir = Fixture::new();
    let mut catalog = Catalog::open(&dir.database()).unwrap();
    let mut files: Vec<_> = (1..=5).map(observation).collect();
    for file in &mut files {
        file.volume = "macos:portable".into();
        file.reliable = false;
    }
    files[0].stamp.created = None;
    seed_include(
        &catalog.db,
        &files[0].volume,
        Path::new("trip"),
        Path::new("/drive").join("trip").as_path(),
    );
    load_folder_rules(&catalog.db).unwrap();
    catalog.merge(&files).unwrap();
    for id in 1..=5 {
        let token = catalog.current(id).unwrap().unwrap();
        catalog.change(token, Some(Decision::Keep)).unwrap();
    }
    files[1].stamp.object = Some(vec![88]);
    files[2].stamp.changed = Some(42);
    files[3].stamp.links = Some(2);
    files[4].path = Path::new("/elsewhere").join(&files[4].relative);
    catalog.begin_scan().unwrap();
    catalog.merge(&files).unwrap();
    assert_eq!(catalog.counts().unwrap().remaining, 5);
}

#[test]
fn portable_moves_restore_marks_only_after_a_full_match_across_restart() {
    for decision in [Decision::Keep, Decision::Skip, Decision::Delete] {
        let dir = Fixture::new();
        let (mut catalog, arrivals) = portable_moves(&dir, &[decision], 1);
        let item = catalog.pending_file(2).unwrap().unwrap();
        let mut hash = Fingerprint {
            sample: [1; 16],
            digest: None,
        };
        catalog.record_fingerprint(&item, &hash).unwrap();
        assert_eq!(catalog.current(2).unwrap().unwrap().decision(), None);
        assert_eq!(catalog.library_progress().unwrap().total, 1);
        drop(catalog);

        let mut catalog = Catalog::open(&dir.database()).unwrap();
        catalog.merge(&arrivals).unwrap();
        moves::finish_scan(&catalog.db).unwrap();
        hash.digest = Some([2; 32]);
        assert_eq!(
            catalog.record_fingerprint(&item, &hash).unwrap(),
            HashUpdate::Moved
        );
        let saved = catalog.saved(decision, 0, 2).unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].file, arrivals[0]);
        assert_eq!(catalog.counts().unwrap().remaining, 0);
        assert_eq!(catalog.duplicate_totals(None).unwrap().extra_files, 0);
        assert!(catalog.undo_target().unwrap().is_none());
    }
}

#[test]
fn portable_moves_never_guess_between_identical_sources_or_destinations() {
    for (old, new) in [(1, 2), (2, 1)] {
        let dir = Fixture::new();
        let (mut catalog, _) = portable_moves(&dir, &vec![Decision::Delete; old], new);
        let hash = Fingerprint {
            sample: [1; 16],
            digest: Some([2; 32]),
        };
        for id in catalog.pending(0).unwrap() {
            let item = catalog.pending_file(id).unwrap().unwrap();
            assert_eq!(
                catalog.record_fingerprint(&item, &hash).unwrap(),
                HashUpdate::Recorded
            );
            assert_eq!(catalog.counts().unwrap().rejected, 0);
        }
    }
}

#[test]
fn a_replaced_move_candidate_cannot_inherit_a_mark() {
    let dir = Fixture::new();
    let (mut catalog, mut arrivals) = portable_moves(&dir, &[Decision::Delete], 1);
    arrivals[0].stamp.modified = Some(42);
    catalog.begin_scan().unwrap();
    catalog.merge(&arrivals).unwrap();
    moves::finish_scan(&catalog.db).unwrap();
    let item = catalog.pending_file(2).unwrap().unwrap();
    let hash = Fingerprint {
        sample: [1; 16],
        digest: Some([2; 32]),
    };
    catalog.record_fingerprint(&item, &hash).unwrap();
    assert_eq!(catalog.current(2).unwrap().unwrap().decision(), None);
}

#[test]
fn portable_moves_do_not_match_later_arrivals() {
    let dir = Fixture::new();
    let (mut catalog, _) = portable_moves(&dir, &[Decision::Delete], 0);
    let mut later = observation(2);
    later.volume = "macos:portable".into();
    later.reliable = false;
    later.stamp.size = 10;
    catalog.merge(&[later]).unwrap();
    moves::finish_scan(&catalog.db).unwrap();
    let item = catalog.pending_file(2).unwrap().unwrap();
    let hash = Fingerprint {
        sample: [1; 16],
        digest: Some([2; 32]),
    };
    catalog.record_fingerprint(&item, &hash).unwrap();
    assert_eq!(catalog.current(2).unwrap().unwrap().decision(), None);
}

#[test]
fn portable_move_respects_a_decision_even_if_returned_to_review() {
    let dir = Fixture::new();
    let (mut catalog, _) = portable_moves(&dir, &[Decision::Delete], 1);
    let item = catalog.pending_file(2).unwrap().unwrap();
    catalog.change(item.token, Some(Decision::Keep)).unwrap();
    catalog
        .reset(catalog.current(2).unwrap().unwrap(), &item.file.path)
        .unwrap();
    let hash = Fingerprint {
        sample: [1; 16],
        digest: Some([2; 32]),
    };
    catalog.record_fingerprint(&item, &hash).unwrap();
    assert_eq!(catalog.current(2).unwrap().unwrap().decision(), None);
}

#[test]
fn portable_move_waits_for_competing_hashes_of_the_same_size() {
    let dir = Fixture::new();
    let (mut catalog, _) = portable_moves(&dir, &[Decision::Keep], 2);
    for id in [2, 3] {
        let item = catalog.pending_file(id).unwrap().unwrap();
        let hash = Fingerprint {
            sample: [1; 16],
            digest: Some([u8::try_from(id).unwrap(); 32]),
        };
        catalog.record_fingerprint(&item, &hash).unwrap();
        assert_eq!(catalog.counts().unwrap().kept, usize::from(id == 3));
    }
    assert_eq!(
        catalog.current(2).unwrap().unwrap().decision(),
        Some(Decision::Keep)
    );
    assert_eq!(catalog.current(3).unwrap().unwrap().decision(), None);
}

fn portable_moves(
    dir: &Fixture,
    decisions: &[Decision],
    arrivals: u64,
) -> (Catalog, Vec<Observation>) {
    let mut catalog = Catalog::open(&dir.database()).unwrap();
    let volume = "macos:portable";
    seed_include(
        &catalog.db,
        volume,
        Path::new("trip"),
        Path::new("/drive/trip"),
    );
    load_folder_rules(&catalog.db).unwrap();
    let portable = |index| {
        let mut file = observation(index);
        file.volume = volume.into();
        file.reliable = false;
        file.stamp.size = 10;
        file
    };
    for (id, decision) in (1..).zip(decisions) {
        catalog.merge(&[portable(id)]).unwrap();
        let item = catalog
            .pending_file(i64::try_from(id).unwrap())
            .unwrap()
            .unwrap();
        let hash = Fingerprint {
            sample: [1; 16],
            digest: Some([2; 32]),
        };
        catalog.record_fingerprint(&item, &hash).unwrap();
        catalog.change(item.token, Some(*decision)).unwrap();
    }
    moves::finish_scan(&catalog.db).unwrap();
    catalog.begin_scan().unwrap();
    let new: Vec<_> = (10..10 + arrivals).map(portable).collect();
    catalog.merge(&new).unwrap();
    // Simulate the scanner verifying absence on a known volume.
    for (id, _) in (1..).zip(decisions) {
        moves::observe(&catalog.db, id, true).unwrap();
        catalog
            .db
            .execute("UPDATE files SET missing=1 WHERE id=?1", [id])
            .unwrap();
    }
    moves::finish_scan(&catalog.db).unwrap();
    (catalog, new)
}

#[test]
fn an_unverified_revision_never_inherits_a_rejection() {
    let dir = Fixture::new();
    let mut catalog = catalog_with_synthetic_includes(&dir);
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
    catalog.add(std::slice::from_ref(&dir.0), false).unwrap();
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
        let saved = catalog.saved(Decision::Keep, 0, 1).unwrap();
        assert_eq!(saved[0].file.path, new);
        assert!(saved[0].available);
        assert_eq!(catalog.counts().unwrap().remaining, 0);
    } else {
        assert_eq!(catalog.counts().unwrap().remaining, 1);
    }
}

#[test]
fn filter_bounds_round_trip_to_the_byte_and_reject_invalid_ranges() {
    let filters = ReviewFilters::parse(None, " 0 ", "9223372036854,775807", false).unwrap();
    assert_eq!(filters.minimum_mb(), "0");
    assert_eq!(filters.maximum_mb(), "9223372036854.775807");
    assert_eq!(ReviewFilters::default().maximum_mb(), "");
    for invalid in [
        "-1",
        ".",
        "1.2.3",
        "1e2",
        "0.0000001",
        "9223372036854.775808",
    ] {
        assert!(
            ReviewFilters::parse(None, invalid, "", false).is_err(),
            "{invalid}"
        );
    }
    assert!(ReviewFilters::parse(None, "1.1", "1.099999", false).is_err());
}

#[test]
fn filters_combine_kind_and_inclusive_sizes_in_every_order() {
    let dir = Fixture::new();
    let mut catalog = catalog_with_synthetic_includes(&dir);
    let mut files: Vec<_> = (1..=6).map(observation).collect();
    files[2].path.set_extension("GIF");
    files[3].stamp.size = 2;
    files[4].stamp.modified = None;
    catalog.merge(&files).unwrap();
    let filters =
        ReviewFilters::parse(Some(MediaKind::Video), ".000002", ".000005", false).unwrap();
    catalog.set_filters(filters).unwrap();
    assert_eq!(catalog.counts().unwrap().remaining, 3);
    for (sort, order) in [
        (Sort::Largest, [5, 2, 4]),
        (Sort::Newest, [2, 4, 5]),
        (Sort::Path, [2, 4, 5]),
    ] {
        let first = catalog.next_candidate(sort, None, false).unwrap().unwrap();
        assert_eq!(first.id, order[0]);
        for [id, next] in order.array_windows() {
            let item = catalog.current(*id).unwrap().unwrap();
            assert_eq!(
                catalog.pending_after(item, sort, None).unwrap().unwrap().id,
                *next
            );
            assert_eq!(catalog.browse(sort, *id, true).unwrap().unwrap().id, *next);
            assert_eq!(catalog.browse(sort, *next, false).unwrap().unwrap().id, *id);
        }
        assert!(catalog.browse(sort, order[0], false).unwrap().is_none());
        assert!(catalog.browse(sort, order[2], true).unwrap().is_none());
    }
}

#[test]
fn review_filters_leave_saved_availability_and_trash_selection_intact() {
    let dir = Fixture::new();
    let mut catalog = catalog_with_synthetic_includes(&dir);
    reject_files(&mut catalog, &[observation(1), observation(2)]);
    let second = catalog.current(2).unwrap().unwrap();
    catalog.change(second, Some(Decision::Keep)).unwrap();
    let images = ReviewFilters::parse(Some(MediaKind::Image), "", "", false).unwrap();
    catalog.set_filters(images).unwrap();
    assert!(catalog.saved(Decision::Keep, 0, 1).unwrap()[0].available);
    let counts = catalog.counts().unwrap();
    assert_eq!((counts.kept, counts.rejected), (1, 1));
    catalog.begin_rejections().unwrap();
    catalog.select_rejections(&Selection::All, true).unwrap();
    assert_eq!(catalog.next_trash().unwrap().unwrap().item.token.id, 1);
}

#[test]
fn saved_decisions_follow_active_exclusions_without_losing_marks() {
    let dir = Fixture::new();
    let excluded = dir.0.join("private");
    let nested = excluded.join("nested");
    let sibling = dir.0.join("private-album");
    fs::create_dir_all(&nested).unwrap();
    fs::create_dir(&sibling).unwrap();
    let kept = nested.join("kept.jpg");
    let skipped = nested.join("skipped.jpg");
    let rejected = nested.join("rejected.jpg");
    let visible = sibling.join("rejected.jpg");
    let mut catalog = Catalog::open(&dir.database()).unwrap();
    catalog.add(std::slice::from_ref(&dir.0), false).unwrap();
    for (path, decision) in [
        (&kept, Decision::Keep),
        (&skipped, Decision::Skip),
        (&rejected, Decision::Delete),
        (&visible, Decision::Delete),
    ] {
        fs::write(path, b"fixture").unwrap();
        catalog.merge(&[Observation::read(path).unwrap()]).unwrap();
        let token = catalog
            .next_candidate(Sort::Path, None, false)
            .unwrap()
            .unwrap();
        catalog.decide(token, decision).unwrap();
    }
    let assert_hidden = |catalog: &mut Catalog| {
        let counts = catalog.counts().unwrap();
        assert_eq!((counts.kept, counts.rejected), (0, 1));
        assert_eq!(catalog.saved_skips().unwrap(), 0);
        assert!(catalog.saved(Decision::Keep, 0, 4).unwrap().is_empty());
        assert!(catalog.saved(Decision::Skip, 0, 4).unwrap().is_empty());
        let rows = catalog.saved(Decision::Delete, 0, 4).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].file.path, visible);
        catalog.begin_rejections().unwrap();
        let rows = catalog.rejections(0, 4, false).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].file.path, visible);
    };

    catalog.add(&[excluded], true).unwrap();
    assert_hidden(&mut catalog);
    drop(catalog);
    let mut catalog = Catalog::open(&dir.database()).unwrap();
    assert_hidden(&mut catalog);

    let rule = catalog
        .sources()
        .unwrap()
        .into_iter()
        .find(|source| source.exclude)
        .unwrap();
    catalog.toggle(rule.id, false).unwrap();
    let counts = catalog.counts().unwrap();
    assert_eq!((counts.kept, counts.rejected), (1, 2));
    assert_eq!(catalog.saved_skips().unwrap(), 1);
    assert_eq!(
        catalog.saved(Decision::Keep, 0, 4).unwrap()[0].file.path,
        kept
    );
    assert_eq!(
        catalog.saved(Decision::Skip, 0, 4).unwrap()[0].file.path,
        skipped
    );
    catalog.begin_rejections().unwrap();
    let rows = catalog.rejections(0, 4, false).unwrap();
    assert!(rows.iter().any(|row| row.file.path == rejected));
    drop(catalog);
    let reopened = Catalog::open(&dir.database()).unwrap();
    let counts = reopened.counts().unwrap();
    assert_eq!((counts.kept, counts.rejected), (1, 2));
    assert_eq!(reopened.saved_skips().unwrap(), 1);
}

#[test]
fn sort_order_is_stable_and_saved() {
    let dir = Fixture::new();
    let mut catalog = catalog_with_synthetic_includes(&dir);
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
fn successors_follow_the_same_order_as_the_queue_including_ties_and_missing_dates() {
    let dir = Fixture::new();
    let mut catalog = catalog_with_synthetic_includes(&dir);
    let mut files = [
        observation(3),
        observation(2),
        observation(4),
        observation(1),
        observation(5),
    ];
    files[0].stamp.size = 4;
    files[1].stamp.modified = None;
    files[3].stamp.modified = Some(i64::MIN);
    files[4].stamp.modified = None;
    catalog.merge(&files).unwrap();
    for (sort, order) in [
        (Sort::Largest, [5, 1, 3, 2, 4]),
        (Sort::Newest, [1, 3, 4, 2, 5]),
        (Sort::Path, [4, 2, 1, 3, 5]),
    ] {
        let mut next = catalog.next_candidate(sort, None, false).unwrap();
        for (index, id) in order.into_iter().enumerate() {
            let current = next.unwrap();
            assert_eq!(current.id, id, "{sort:?}");
            assert_eq!(
                catalog
                    .queue_position(current, sort, None, order.len())
                    .unwrap(),
                Some(index + 1)
            );
            next = catalog.pending_after(current, sort, None).unwrap();
        }
        assert!(next.is_none());
    }
}

#[test]
fn neighbor_lookups_seek_the_ordered_index_in_both_directions() {
    let dir = Fixture::new();
    let catalog = Catalog::open(&dir.database()).unwrap();
    for sort in [Sort::Largest, Sort::Newest, Sort::Path] {
        for direction in [
            review::Neighbor::Pending,
            review::Neighbor::Next,
            review::Neighbor::Previous,
        ] {
            let mut query = catalog
                .db
                .prepare(&format!("EXPLAIN QUERY PLAN {}", sort.neighbor(direction)))
                .unwrap();
            let values = vec![1; query.parameter_count()];
            let plan = query
                .query_map(rusqlite::params_from_iter(values), |row| {
                    row.get::<_, String>(3)
                })
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            println!("{plan:?}");
            assert!(
                plan.iter()
                    .any(|step| step.contains("SEARCH eligible") && step.contains(",id)")),
                "{plan:?}"
            );
            assert!(plan.iter().all(|step| !step.contains("TEMP B-TREE")));
        }
    }
}

#[test]
#[ignore = "Measures a large catalog separately from the fast suite."]
fn large_index_uses_ordered_lookups() {
    use std::time::Instant;

    let dir = Fixture::new();
    let mut catalog = catalog_with_synthetic_includes(&dir);
    let start = Instant::now();
    for batch in 0..1000 {
        let files = (0..100)
            .map(|id| observation(batch * 100 + id))
            .collect::<Vec<_>>();
        catalog.merge(&files).unwrap();
    }
    println!("100,000 observations in {:?}", start.elapsed());
    check_middle_neighbors(&catalog);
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
    check_duplicate_totals(&catalog, group);
    for backwards in [false, true] {
        let peers = catalog.peers(group, 25_000, 40_000, 32, backwards).unwrap();
        assert_eq!(peers.len(), 32);
        assert_eq!(peers[0].token.id, if backwards { 40_000 } else { 25_001 });
    }
    assert_eq!(catalog.hash_totals().unwrap().files, (50_000, 100_000));
    check_filtered_lookups(&catalog);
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
    catalog
        .db
        .execute("UPDATE files SET mark=-2 WHERE id<=50001", [])
        .unwrap();
    let start = Instant::now();
    catalog.begin_rejections().unwrap();
    catalog.select_rejections(&Selection::All, true).unwrap();
    let last = catalog.rejections(50_000, 32, false).unwrap();
    assert_eq!(last.len(), 1);
    assert_eq!(last[0].rejection.as_ref().unwrap().folder.selected, 50_001);
    let warnings = catalog.inspect_copies().unwrap();
    assert_eq!((warnings.all_selected, warnings.unhashed), (1, 1));
    println!(
        "Select and count matches for 50,001 paths in {:?}",
        start.elapsed()
    );
    let plan = catalog
        .db
        .prepare(&format!("EXPLAIN QUERY PLAN {}", trash::COUNT_COPIES))
        .unwrap()
        .query_map([], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    println!("{plan:?}");
    assert!(
        plan.iter()
            .any(|step| step.contains("SEARCH f USING INDEX by_digest"))
    );
    assert!(!plan.iter().any(|step| step.starts_with("SCAN f ")));
}

fn check_duplicate_totals(catalog: &Catalog, group: CopyGroup) {
    use std::time::Instant;

    let start = Instant::now();
    let expected = DuplicateTotals {
        extra_files: 49_999,
        duplicated: 49_999,
        recoverable: 49_999,
    };
    assert_eq!(catalog.duplicate_totals(None).unwrap(), expected);
    assert_eq!(catalog.duplicate_totals(Some(group)).unwrap(), expected);
    println!(
        "Global and group storage totals for 50,000 copies in {:?}",
        start.elapsed()
    );
}

fn check_filtered_lookups(catalog: &Catalog) {
    use std::time::Instant;

    for (filters, expected) in [
        (ReviewFilters::default(), 100_000),
        (
            ReviewFilters::parse(None, "0.049", "0.051", false).unwrap(),
            2_001,
        ),
        (ReviewFilters::parse(None, "", "", true).unwrap(), 50_000),
        (
            ReviewFilters::parse(Some(MediaKind::Image), "", "", false).unwrap(),
            0,
        ),
    ] {
        catalog.set_filters(filters).unwrap();
        let start = Instant::now();
        assert_eq!(catalog.counts().unwrap().remaining, expected);
        println!("{expected} matches counted in {:?}", start.elapsed());
        let start = Instant::now();
        for sort in [Sort::Largest, Sort::Newest, Sort::Path] {
            let first = catalog.next_candidate(sort, None, false).unwrap();
            assert_eq!(first.is_some(), expected > 0);
        }
        println!("Three first-file lookups in {:?}", start.elapsed());
    }
}

fn check_middle_neighbors(catalog: &Catalog) {
    use std::time::Instant;

    let start = Instant::now();
    let middle = catalog.current(50_000).unwrap().unwrap();
    assert_eq!(
        catalog
            .queue_position(middle, Sort::Largest, None, 100_000)
            .unwrap(),
        Some(50_001)
    );
    assert_eq!(
        catalog
            .queue_position(middle, Sort::Newest, None, 100_000)
            .unwrap(),
        Some(50_000)
    );
    println!(
        "Two middle ranks across 100,000 files in {:?}",
        start.elapsed()
    );
    for sort in [Sort::Largest, Sort::Newest, Sort::Path] {
        for forward in [true, false] {
            let next = catalog.browse(sort, 50_000, forward).unwrap().unwrap();
            let back = catalog.browse(sort, next.id, !forward).unwrap().unwrap();
            assert_eq!(back.id, 50_000);
        }
    }
}

fn observation(index: u64) -> Observation {
    let relative = Path::new("trip").join(format!("{index}.mp4"));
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

fn catalog_with_synthetic_includes(dir: &Fixture) -> Catalog {
    let catalog = Catalog::open(&dir.database()).unwrap();
    let relative = Path::new("trip");
    let path = Path::new("/drive").join(relative);
    for volume in ["drive A", "drive B", "another drive"] {
        seed_include(&catalog.db, volume, relative, &path);
    }
    load_folder_rules(&catalog.db).unwrap();
    catalog
}

fn seed_include(db: &Connection, volume: &str, relative: &Path, path: &Path) {
    db.execute(
        "INSERT INTO sources(volume,relative,path,enabled,exclude) VALUES(?1,?2,?3,1,0)",
        params![volume, encode(relative), encode(path)],
    )
    .unwrap();
}
