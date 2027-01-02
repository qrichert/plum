use std::path::Path;

use super::*;
use crate::identity::Observation;
use crate::review::Decision;
use crate::scan::MediaKind;
use crate::test_support::Fixture;

impl UpdateReceiver {
    fn next(&self) -> Update {
        self.ready.recv_timeout(Duration::from_secs(10)).unwrap();
        self.take()
    }
}

#[test]
fn rejected_selection_is_local_to_the_page_and_current_scan() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    decide(&mut worker, Decision::Delete);
    assert!(
        worker
            .handle(Command::Select(Selection::All, true))
            .is_err()
    );
    worker.handle(Command::Show(Page::Rejected)).unwrap();
    worker.update_snapshot().unwrap();
    let row = worker.state.rows[0].clone();
    let stale = Selection::File(row.token, dir.0.join("other.jpg"));
    assert!(worker.handle(Command::Select(stale, true)).is_err());
    let eligible = usize::from(row.file.reliable);
    worker
        .handle(Command::Select(
            Selection::File(row.token, row.file.path),
            true,
        ))
        .unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.selection.eligible, eligible);
    assert_eq!(worker.state.selection.selected, eligible);
    assert_eq!(worker.state.selection.blocked, 1 - eligible);
    if eligible == 0 {
        return;
    }
    worker.handle(Command::Show(Page::Kept)).unwrap();
    worker.handle(Command::Show(Page::Rejected)).unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.selection.selected, 0);
    worker
        .handle(Command::Select(Selection::All, true))
        .unwrap();
    worker.handle(Command::Refresh).unwrap();
    assert!(
        worker
            .handle(Command::Select(Selection::All, true))
            .is_err()
    );
    finish(&mut worker);
    assert_eq!(worker.state.selection.selected, 0);
    assert_eq!(worker.state.rejected, 1);
}

#[test]
fn mixed_deleted_selection_can_be_unmarked_but_not_inspected_or_trashed() {
    let dir = Fixture::new();
    let main = dir.0.join("main");
    let unchecked = dir.0.join("unchecked");
    fs::create_dir(&main).unwrap();
    fs::create_dir(&unchecked).unwrap();
    let available = media(&dir, "main/available.jpg", 2);
    let unavailable = media(&dir, "unchecked/unavailable.jpg", 1);
    if !available.reliable {
        return;
    }
    let mut worker = open(&dir);
    worker
        .handle(Command::Add {
            paths: vec![main, unchecked.clone()],
            exclude: false,
        })
        .unwrap();
    finish(&mut worker);
    worker.handle(Command::Show(Page::Review)).unwrap();
    worker.update_snapshot().unwrap();
    decide(&mut worker, Decision::Delete);
    decide(&mut worker, Decision::Delete);
    let source = worker
        .state
        .sources
        .iter()
        .find(|(source, _)| source.path == unchecked)
        .unwrap()
        .0
        .id;
    worker.handle(Command::Toggle(source, false)).unwrap();
    finish(&mut worker);
    worker.handle(Command::Show(Page::Rejected)).unwrap();
    worker
        .handle(Command::Select(Selection::All, true))
        .unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.selection.eligible, 1);
    assert_eq!(worker.state.selection.selected, 1);
    assert_eq!(worker.state.selection.blocked, 1);
    assert_eq!(worker.state.selection.selected_bytes, 2);
    assert!(worker.handle(Command::PrepareTrash).is_err());
    assert!(worker.handle(Command::Inspect).is_err());
    assert!(worker.state.inspection.is_none());

    worker.handle(Command::UnmarkSelected).unwrap();
    worker.update_snapshot().unwrap();
    assert!(worker.state.rows.is_empty());
    assert_eq!(worker.state.selection.selected, 0);
    assert_eq!(worker.state.selection.blocked, 0);
    worker.handle(Command::Show(Page::Review)).unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(path(&worker), available.path);
    act(&mut worker, Action::Undo);
    assert_eq!(worker.state.rejected, 1);
    assert_eq!(path(&worker), available.path);
    assert_eq!(fs::read(available.path).unwrap(), [0; 2]);
    assert_eq!(fs::read(unavailable.path).unwrap(), [0]);
}

#[test]
fn direct_trash_still_requires_a_fresh_confirmation_for_verified_files() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    if !Observation::read(path(&worker)).unwrap().reliable || !crate::trash::available() {
        return;
    }
    let changed = path(&worker).to_owned();
    decide(&mut worker, Decision::Delete);
    let valid = path(&worker).to_owned();
    decide(&mut worker, Decision::Delete);
    worker.handle(Command::Show(Page::Rejected)).unwrap();
    assert!(worker.handle(Command::PrepareTrash).is_err());
    worker
        .handle(Command::Select(Selection::All, true))
        .unwrap();
    fs::write(&changed, b"changed").unwrap();
    worker.handle(Command::PrepareTrash).unwrap();
    assert!(worker.handle(Command::MoveToTrash(1)).is_err());
    finish_inspection(&mut worker);
    let Some(Inspection::Ready {
        id,
        warnings,
        direct: true,
    }) = worker.state.inspection
    else {
        panic!("Expected a confirmation");
    };
    assert_eq!(warnings.excluded, 1);
    assert_eq!(worker.state.selection.selected, 1);
    assert_eq!(worker.state.selection.selected_bytes, 1);
    worker.handle(Command::CloseInspection).unwrap();
    assert!(worker.handle(Command::MoveToTrash(id)).is_err());
    assert_eq!(fs::read(&valid).unwrap(), [0]);
    worker.handle(Command::PrepareTrash).unwrap();
    finish_inspection(&mut worker);
    let Some(Inspection::Ready { id: second, .. }) = worker.state.inspection else {
        unreachable!();
    };
    assert!(worker.handle(Command::MoveToTrash(id)).is_err());
    worker.handle(Command::MoveToTrash(second)).unwrap();
    let mut moved = Vec::new();
    worker
        .trash_step(|file| {
            moved.push(file.to_owned());
            Ok(())
        })
        .unwrap();
    assert_eq!(moved, vec![valid]);
    assert_eq!(fs::read(changed).unwrap(), b"changed");
}

#[test]
fn inspection_warns_when_the_last_retained_match_disappears_after_scanning() {
    let dir = Fixture::new();
    if !media(&dir, "one.jpg", 5).reliable {
        return;
    }
    media(&dir, "two.jpg", 5);
    media(&dir, "three.jpg", 5);
    let mut worker = start_review(&dir);
    finish_hashing(&mut worker);
    let token = worker.state.current.as_ref().unwrap().token;
    worker.show_copies(token, CopyDirection::First).unwrap();
    let others = worker.state.copies.as_ref().unwrap().rows.clone();
    decide(&mut worker, Decision::Delete);
    worker.handle(Command::Show(Page::Rejected)).unwrap();
    worker
        .handle(Command::Select(Selection::All, true))
        .unwrap();
    // The failed first candidate must not hide an accessible second
    // copy. Removing both leaves only stale evidence from the scan.
    for (index, row) in others.iter().enumerate() {
        fs::rename(&row.path, dir.0.join(format!("away{index}"))).unwrap();
        worker.handle(Command::Inspect).unwrap();
        finish_inspection(&mut worker);
        let Some(Inspection::Ready { warnings, .. }) = worker.state.inspection else {
            unreachable!()
        };
        assert_eq!(warnings.all_selected, 0);
        assert_eq!(warnings.unverified, index);
        worker.handle(Command::CloseInspection).unwrap();
    }
}

#[test]
fn inspection_leaves_out_changed_files_without_touching_either_file() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    let first = path(&worker).to_owned();
    decide(&mut worker, Decision::Delete);
    let second = path(&worker).to_owned();
    decide(&mut worker, Decision::Delete);
    worker.handle(Command::Show(Page::Rejected)).unwrap();
    worker.update_snapshot().unwrap();
    if !Observation::read(&first).unwrap().reliable {
        return;
    }
    worker
        .handle(Command::Select(Selection::All, true))
        .unwrap();
    worker.update_snapshot().unwrap();
    fs::write(&first, b"changed").unwrap();
    worker.handle(Command::Inspect).unwrap();
    finish_inspection(&mut worker);
    assert_eq!(worker.state.selection.selected, 1);
    assert_eq!(worker.state.selection.selected_bytes, 1);
    let row = worker
        .state
        .rows
        .iter()
        .find(|row| row.file.path == first)
        .unwrap();
    assert!(row.rejection.as_ref().unwrap().issue.is_some());
    assert_eq!(fs::read(first).unwrap(), b"changed");
    assert_eq!(fs::read(second).unwrap(), [0]);
    worker.handle(Command::CloseInspection).unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.selection.selected, 1);
    assert_eq!(worker.state.rejected, 2);
}

#[test]
fn inspection_drops_a_disproved_copy_but_keeps_offline_evidence() {
    let dir = Fixture::new();
    if !media(&dir, "one.jpg", 5).reliable {
        return;
    }
    let changed = media(&dir, "two.jpg", 5);
    let offline = media(&dir, "three.jpg", 5);
    let mut worker = start_review(&dir);
    finish_hashing(&mut worker);
    for _ in 0..3 {
        decide(&mut worker, Decision::Delete);
    }
    worker.handle(Command::Show(Page::Rejected)).unwrap();
    worker.update_snapshot().unwrap();
    worker
        .handle(Command::Select(Selection::All, true))
        .unwrap();
    fs::write(changed.path, b"different contents").unwrap();
    fs::rename(offline.path, dir.0.join("away")).unwrap();
    worker.handle(Command::Inspect).unwrap();
    finish_inspection(&mut worker);
    let selected = worker
        .state
        .rows
        .iter()
        .find_map(|row| row.rejection.as_ref().filter(|_| row.selected))
        .unwrap();
    let copies = selected.copies.unwrap();
    assert_eq!((copies.known, copies.selected, copies.outside), (2, 1, 1));
    assert!(
        matches!(worker.state.inspection, Some(Inspection::Ready {warnings,..}) if warnings.unverified==1)
    );
}

#[test]
fn inspection_holds_fingerprint_results_until_returning_to_the_list() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    if !Observation::read(path(&worker)).unwrap().reliable {
        return;
    }
    decide(&mut worker, Decision::Delete);
    worker.handle(Command::Show(Page::Rejected)).unwrap();
    worker.update_snapshot().unwrap();
    worker
        .handle(Command::Select(Selection::All, true))
        .unwrap();
    worker.handle(Command::Inspect).unwrap();
    let (commands, requests) = mpsc::channel();
    let (updates, results) = update_channel(egui::Context::default());
    let thread = thread::spawn(move || {
        worker.run(&requests, &updates).unwrap();
    });
    let mut replies = 0;
    loop {
        let update = results.next();
        replies += update.replies;
        let state = update.state;
        assert_eq!(state.hashing.completed, 0);
        if let Some(Inspection::Ready { warnings, .. }) = state.inspection {
            assert_eq!(replies, 1);
            assert_eq!(warnings.unhashed, 1);
            break;
        }
    }
    commands.send(Command::CloseInspection).unwrap();
    let mut update = results.next();
    assert_eq!(update.replies, 1);
    assert!(update.state.inspection.is_none() && !update.state.hashing.paused);
    while update.state.hashing.active {
        update = results.next();
        assert_eq!(update.replies, 0);
    }
    assert_eq!(update.state.hashing.completed, 2);
    drop(commands);
    thread.join().unwrap();
}

#[test]
fn inspection_can_be_cancelled_and_restarted_across_page_boundaries() {
    let dir = Fixture::new();
    if !media(&dir, "first.jpg", 1).reliable {
        return;
    }
    for index in 0..PAGE_SIZE {
        media(&dir, &format!("rest-{index}.jpg"), 1);
    }
    let mut worker = start_review(&dir);
    worker.handle(Command::HashPause(true)).unwrap();
    for _ in 0..=PAGE_SIZE {
        decide(&mut worker, Decision::Delete);
    }
    worker.handle(Command::Show(Page::Rejected)).unwrap();
    worker.update_snapshot().unwrap();
    worker
        .handle(Command::Select(Selection::All, true))
        .unwrap();
    worker
        .handle(Command::SavedWindow(PAGE_SIZE - 1..PAGE_SIZE + 1))
        .unwrap();
    worker.update_snapshot().unwrap();
    let last = worker.state.rows[1].clone();
    worker.handle(Command::Inspect).unwrap();
    worker.handle(Command::CloseInspection).unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.offset, PAGE_SIZE - 1);
    assert_eq!(worker.state.rows.len(), 2);
    worker.handle(Command::Inspect).unwrap();
    finish_inspection(&mut worker);
    assert_eq!(worker.state.offset, 0);
    assert_eq!(worker.state.selection.selected, PAGE_SIZE + 1);
    assert!(
        matches!(worker.state.inspection, Some(Inspection::Ready {warnings:w,..}) if w.unhashed == PAGE_SIZE + 1)
    );
    assert!(
        worker
            .handle(Command::Select(Selection::All, false))
            .is_err()
    );
    assert!(worker.handle(Command::UnmarkSelected).is_err());
    let inspected = &worker.state.rows[0];
    assert!(
        worker
            .handle(Command::SelectOnly(
                Page::Rejected,
                inspected.token,
                inspected.file.path.clone(),
            ))
            .is_err()
    );
    worker
        .handle(Command::SavedWindow(PAGE_SIZE..PAGE_SIZE * 2))
        .unwrap();
    worker.update_snapshot().unwrap();
    worker
        .handle(Command::Reset(last.token, last.file.path))
        .unwrap();
    worker.update_snapshot().unwrap();
    assert!(worker.state.inspection.is_none());
    assert_eq!(worker.state.selection.selected, PAGE_SIZE);
    assert_eq!(worker.state.remaining, 1);
    assert!(worker.catalog.hashing_paused().unwrap());
}

fn finish_inspection(worker: &mut Worker) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while worker.check.is_some() {
        assert!(Instant::now() < deadline);
        worker.check_step().unwrap();
    }
    worker.update_snapshot().unwrap();
    assert!(matches!(
        worker.state.inspection,
        Some(Inspection::Ready { .. })
    ));
}

#[test]
fn trash_confirmation_expires_on_cancel_and_cannot_be_replayed() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    if !Observation::read(path(&worker)).unwrap().reliable || !crate::trash::available() {
        return;
    }
    decide(&mut worker, Decision::Delete);
    assert!(worker.handle(Command::MoveToTrash(1)).is_err());
    let first = inspect_all(&mut worker);
    worker.handle(Command::CloseInspection).unwrap();
    let second = inspect_all(&mut worker);
    assert!(worker.handle(Command::MoveToTrash(first)).is_err());
    worker.handle(Command::MoveToTrash(second)).unwrap();
    assert!(worker.handle(Command::MoveToTrash(second)).is_err());
    assert!(worker.handle(Command::Refresh).is_err());
    assert!(worker.handle(Command::Show(Page::Review)).is_err());
    worker.handle(Command::StopTrash).unwrap();
    assert!(worker.handle(Command::MoveToTrash(second)).is_err());
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.selection.selected, 0);
    assert_eq!(worker.state.trash_report.unwrap().moved, 0);
    assert_eq!(fs::read(dir.0.join("two.jpg")).unwrap(), [0; 2]);
}

#[test]
fn trash_rechecks_a_replaced_file_and_never_touches_its_new_occupant() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    let first = path(&worker).to_owned();
    if !Observation::read(&first).unwrap().reliable || !crate::trash::available() {
        return;
    }
    decide(&mut worker, Decision::Delete);
    let id = inspect_all(&mut worker);
    worker.handle(Command::MoveToTrash(id)).unwrap();
    fs::rename(&first, dir.0.join("renamed.jpg")).unwrap();
    fs::write(&first, [1; 2]).unwrap();
    worker
        .trash_step(|_| panic!("replacement reached Trash"))
        .unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.trash_report.unwrap().failed, 1);
    assert_eq!(worker.state.selection.eligible, 0);
    assert_eq!(fs::read(first).unwrap(), [1; 2]);
    assert_eq!(fs::read(dir.0.join("renamed.jpg")).unwrap(), [0; 2]);
}

#[cfg(unix)]
#[test]
fn trash_does_not_follow_a_replaced_parent_to_the_same_file() {
    let dir = Fixture::new();
    let album = dir.0.join("album");
    fs::create_dir(&album).unwrap();
    if !media(&dir, "album/first.jpg", 1).reliable || !crate::trash::available() {
        return;
    }
    let mut worker = start_review(&dir);
    decide(&mut worker, Decision::Delete);
    let id = inspect_all(&mut worker);
    worker.handle(Command::MoveToTrash(id)).unwrap();
    let renamed = dir.0.join("renamed");
    fs::rename(&album, &renamed).unwrap();
    std::os::unix::fs::symlink(&renamed, &album).unwrap();
    worker
        .trash_step(|_| panic!("followed a parent symlink"))
        .unwrap();
    assert_eq!(worker.state.trash_report.unwrap().failed, 1);
    assert_eq!(fs::read(renamed.join("first.jpg")).unwrap(), [0]);
}

#[test]
fn trash_never_retries_a_disconnected_source_when_it_returns() {
    let dir = Fixture::new();
    let drive = dir.0.join("drive");
    fs::create_dir(&drive).unwrap();
    if !media(&dir, "drive/first.jpg", 1).reliable || !crate::trash::available() {
        return;
    }
    let mut worker = open(&dir);
    worker
        .handle(Command::Add {
            paths: vec![drive.clone()],
            exclude: false,
        })
        .unwrap();
    finish(&mut worker);
    worker.handle(Command::Show(Page::Review)).unwrap();
    worker.update_snapshot().unwrap();
    decide(&mut worker, Decision::Delete);
    let id = inspect_all(&mut worker);
    worker.handle(Command::MoveToTrash(id)).unwrap();
    let offline = dir.0.join("offline");
    fs::rename(&drive, &offline).unwrap();
    worker
        .trash_step(|_| panic!("missing drive reached Trash"))
        .unwrap();
    assert_eq!(worker.state.trash_report.unwrap().failed, 1);
    fs::rename(offline, &drive).unwrap();
    worker.handle(Command::Refresh).unwrap();
    finish(&mut worker);
    assert!(worker.handle(Command::MoveToTrash(id)).is_err());
    assert_eq!(worker.state.selection.selected, 0);
    assert_eq!(worker.state.rejected, 1);
    assert_eq!(fs::read(drive.join("first.jpg")).unwrap(), [0]);
}

#[test]
fn trash_recovery_identifies_the_interrupted_path_without_resuming_the_batch() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    if !Observation::read(path(&worker)).unwrap().reliable || !crate::trash::available() {
        return;
    }
    decide(&mut worker, Decision::Delete);
    decide(&mut worker, Decision::Delete);
    let id = inspect_all(&mut worker);
    worker.handle(Command::MoveToTrash(id)).unwrap();
    let pending = worker.catalog.next_trash().unwrap().unwrap().item;
    drop(worker);
    let worker = open(&dir);
    let message = worker.state.error.as_ref().unwrap();
    assert!(message.contains(&pending.file.path.display().to_string()));
    assert_eq!(path(&worker), pending.file.path);
    assert_eq!(worker.state.rejected, 1);
    assert!(worker.state.inspection.is_none());
}

#[test]
fn trash_stop_leaves_unstarted_files_rejected_and_restore_is_fresh() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    if !Observation::read(path(&worker)).unwrap().reliable || !crate::trash::available() {
        return;
    }
    worker.handle(Command::HashPause(true)).unwrap();
    decide(&mut worker, Decision::Delete);
    decide(&mut worker, Decision::Delete);
    let id = inspect_all(&mut worker);
    worker.handle(Command::MoveToTrash(id)).unwrap();
    let bin = dir.0.join("moved");
    let mut original = None;
    worker
        .trash_step(|path| {
            original = Some(path.to_owned());
            fs::rename(path, &bin)
        })
        .unwrap();
    worker.handle(Command::StopTrash).unwrap();
    worker.update_snapshot().unwrap();
    let report = worker.state.trash_report.unwrap();
    assert_eq!((report.total, report.moved, report.failed), (2, 1, 0));
    assert_eq!(worker.state.rejected, 1);
    assert_eq!(worker.state.selection.selected, 0);
    assert_eq!(worker.state.undo, Some(worker.state.rows[0].token));
    assert!(worker.state.hashing.paused);
    assert_eq!(worker.state.hashing.total, 1);
    drop(worker);
    fs::rename(bin, original.as_ref().unwrap()).unwrap();
    let reopened = open(&dir);
    assert_eq!(path(&reopened), original.unwrap());
    assert_eq!(reopened.state.rejected, 1);
    assert!(reopened.state.error.is_none());
}

#[test]
fn trash_failure_survives_restart_and_requires_fresh_confirmation() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    if !Observation::read(path(&worker)).unwrap().reliable || !crate::trash::available() {
        return;
    }
    decide(&mut worker, Decision::Delete);
    decide(&mut worker, Decision::Delete);
    let id = inspect_all(&mut worker);
    worker.handle(Command::MoveToTrash(id)).unwrap();
    worker
        .trash_step(|_| Err(std::io::Error::other("read-only")))
        .unwrap();
    worker
        .trash_step(|path| fs::rename(path, dir.0.join("moved")))
        .unwrap();
    worker.update_snapshot().unwrap();
    let report = worker.state.trash_report.unwrap();
    assert_eq!((report.moved, report.failed), (1, 1));
    drop(worker);
    let mut worker = open(&dir);
    worker.handle(Command::Show(Page::Rejected)).unwrap();
    worker.update_snapshot().unwrap();
    let row = &worker.state.rows[0];
    assert!(row.file.path.is_file());
    assert_eq!(
        row.rejection.as_ref().unwrap().failure.as_deref(),
        Some("read-only")
    );
    assert_eq!(worker.state.selection.selected, 0);
    assert!(worker.handle(Command::MoveToTrash(id)).is_err());
    let retry = inspect_all(&mut worker);
    worker.handle(Command::MoveToTrash(retry)).unwrap();
    worker
        .trash_step(|path| fs::rename(path, dir.0.join("retried")))
        .unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.rejected, 0);
    assert_eq!(worker.state.trash_report.unwrap().moved, 1);
}

fn inspect_all(worker: &mut Worker) -> u64 {
    worker.handle(Command::Show(Page::Rejected)).unwrap();
    worker
        .handle(Command::Select(Selection::All, true))
        .unwrap();
    worker.handle(Command::Inspect).unwrap();
    finish_inspection(worker);
    let Some(Inspection::Ready { id, .. }) = worker.state.inspection else {
        panic!("inspection did not finish")
    };
    id
}

#[test]
fn first_launch_waits_for_explicit_sources() {
    let dir = Fixture::new();
    let worker = open(&dir);
    assert_eq!(worker.state.page, Page::Folders);
    assert!(worker.state.sources.is_empty());
    assert!(worker.state.current.is_none());
}

#[test]
fn new_batches_never_interrupt_a_preview() {
    let dir = Fixture::new();
    let mut worker = open(&dir);
    worker
        .catalog
        .add(std::slice::from_ref(&dir.0), false)
        .unwrap();
    let first = media(&dir, "small.jpg", 1);
    let large = media(&dir, "large.mp4", 9);
    worker.state.page = Page::Review;
    worker.state.scanning = true;
    worker.receive(Batch::Files(vec![first.clone()])).unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(path(&worker), first.path);
    worker.receive(Batch::Files(vec![large.clone()])).unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(path(&worker), first.path);
    decide(&mut worker, Decision::Keep);
    assert_eq!(path(&worker), large.path);
    assert!(worker.state.scanning);
}

#[test]
fn playhead_identity_survives_decisions_and_page_changes_but_not_replacement() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    let original = crate::library_preview(&worker.state).unwrap().0;
    decide(&mut worker, Decision::Keep);
    act(&mut worker, Action::Previous);
    assert_eq!(crate::library_preview(&worker.state).unwrap().0, original);
    act(&mut worker, Action::Undo);
    worker.handle(Command::Show(Page::Folders)).unwrap();
    assert!(crate::library_preview(&worker.state).is_none());
    worker.handle(Command::Show(Page::Review)).unwrap();
    assert_eq!(crate::library_preview(&worker.state).unwrap().0, original);
    let original_path = path(&worker).to_owned();
    fs::write(&original_path, [1; 15]).unwrap();
    worker.handle(Command::Refresh).unwrap();
    finish(&mut worker);
    let (replacement, current_path) = crate::library_preview(&worker.state).unwrap();
    assert_eq!(current_path, original_path);
    assert_ne!(replacement, original);
}

#[test]
fn replacing_a_preview_invalidates_its_delete() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    let original = path(&worker).to_owned();
    let token = worker.state.current.as_ref().unwrap().token;
    fs::write(&original, b"new contents").unwrap();
    assert!(
        worker
            .handle(Command::Review(
                Action::Decide(Decision::Delete),
                Some(token)
            ))
            .is_err()
    );
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.rejected, 0);
    assert_ne!(path(&worker), original);
    assert!(worker.state.undo.is_none());
}

#[test]
fn an_external_request_cannot_follow_navigation_to_a_different_file() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    let first = worker.state.current.clone().unwrap();
    act(&mut worker, Action::Next);
    let current = path(&worker).to_path_buf();
    assert!(
        worker
            .external_file(Page::Review, first.token, &first.path)
            .is_err()
    );
    assert_eq!(path(&worker), current);
    assert_eq!(worker.state.remaining, 2);
    assert!(worker.catalog.undo_target().unwrap().is_none());
}

#[test]
fn an_external_request_does_not_follow_a_rename_with_the_same_token() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    let old = worker.state.current.clone().unwrap();
    let new = dir.0.join("renamed.jpg");
    fs::rename(&old.path, &new).unwrap();
    let file = Observation::read(&new).unwrap();
    let confirmed_move =
        file.reliable && file.stamp.created.is_some() && file.stamp.links == Some(1);
    worker.catalog.merge(&[file]).unwrap();
    if confirmed_move {
        assert_eq!(worker.catalog.lookup(old.token).unwrap().unwrap().path, new);
        assert!(
            worker
                .external_file(Page::Review, old.token, &old.path)
                .is_err()
        );
    }
}

#[test]
fn external_actions_on_saved_files_leave_decisions_and_order_intact() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    let first = path(&worker).to_path_buf();
    decide(&mut worker, Decision::Delete);
    let next = path(&worker).to_path_buf();
    worker.handle(Command::Show(Page::Rejected)).unwrap();
    worker.update_snapshot().unwrap();
    let token = worker.state.rows[0].token;
    let file = worker.external_file(Page::Rejected, token, &first).unwrap();
    assert_eq!(file, Observation::read(&first).unwrap());
    assert!(worker.external_file(Page::Kept, token, &first).is_err());
    assert_eq!(worker.catalog.undo_target().unwrap(), Some(token));
    assert_eq!(worker.catalog.counts().unwrap().rejected, 1);
    assert_eq!(fs::read(first).unwrap(), [0; 2]);
    worker.handle(Command::Show(Page::Review)).unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(path(&worker), next);
}

#[test]
fn a_stale_saved_row_cannot_open_an_offline_file() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    decide(&mut worker, Decision::Keep);
    worker.handle(Command::Show(Page::Kept)).unwrap();
    worker.update_snapshot().unwrap();
    let row = worker.state.rows[0].clone();
    let source = worker.state.sources[0].0.id;
    worker
        .receive(Batch::Status(source, Status::Offline))
        .unwrap();
    assert!(
        worker
            .external_file(Page::Kept, row.token, &row.file.path)
            .is_err()
    );
    assert_eq!(worker.catalog.counts().unwrap().kept, 1);
    assert!(worker.catalog.current(row.token.id).unwrap().is_none());
}

#[test]
fn browsing_corrects_a_prior_rejection_and_undo_restores_it() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    let first = path(&worker).to_owned();
    decide(&mut worker, Decision::Delete);
    act(&mut worker, Action::Previous);
    assert_eq!(path(&worker), first);
    decide(&mut worker, Decision::Keep);
    assert_eq!(worker.state.rejected, 0);
    act(&mut worker, Action::Undo);
    assert_eq!(path(&worker), first);
    assert_eq!(worker.state.rejected, 1);
    act(&mut worker, Action::Undo);
    assert_eq!(worker.state.remaining, 2);
    assert_eq!(fs::read(first).unwrap(), [0; 2]);
}

#[test]
fn browsing_forward_preserves_bypassed_files() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    let first = path(&worker).to_owned();
    act(&mut worker, Action::Next);
    assert_ne!(path(&worker), first);
    decide(&mut worker, Decision::Keep);
    assert_eq!(path(&worker), first);
    assert_eq!(worker.state.remaining, 1);
}

#[test]
fn live_filter_updates_keep_decisions_locked_until_the_last_response() {
    let (mut library, requests, updates) = library_channels(Snapshot::default(), 0);
    let videos = ReviewFilters::parse(Some(MediaKind::Video), "", "", false).unwrap();
    library.send(Command::Filter(videos));
    library.send(Command::Filter(ReviewFilters::default()));
    assert!(matches!(requests.try_recv(), Ok(Command::Filter(value)) if value == videos));
    assert!(
        matches!(requests.try_recv(), Ok(Command::Filter(value)) if value == ReviewFilters::default())
    );
    updates.send(Snapshot::default(), false).unwrap();
    updates
        .send(
            Snapshot {
                filters: videos,
                ..Snapshot::default()
            },
            true,
        )
        .unwrap();
    library.poll();
    assert!(library.busy());
    library.send(Command::Review(Action::Decide(Decision::Delete), None));
    assert!(requests.try_recv().is_err());
    updates.send(Snapshot::default(), true).unwrap();
    library.poll();
    assert!(!library.busy());
    assert_eq!(library.state.filters, ReviewFilters::default());
}

#[test]
fn unread_replies_unlock_input_together_even_after_more_progress() {
    let (mut library, _requests, updates) = library_channels(Snapshot::default(), 2);
    updates.send(Snapshot::default(), true).unwrap();
    updates.send(Snapshot::default(), true).unwrap();
    let latest = Snapshot {
        found: 10,
        ..Snapshot::default()
    };
    updates.send(latest, false).unwrap();
    library.poll();
    assert!(!library.busy());
    assert_eq!(library.state.found, 10);
}

#[test]
fn progress_arriving_between_wakeup_and_read_uses_the_same_notification() {
    let (updates, receiver) = update_channel(egui::Context::default());
    updates.send(Snapshot::default(), true).unwrap();
    receiver.ready.try_recv().unwrap();
    let latest = Snapshot {
        found: 5,
        ..Snapshot::default()
    };
    updates.send(latest, false).unwrap();
    let update = receiver.take();
    assert_eq!(update.state.found, 5);
    assert_eq!(update.replies, 1);
    assert!(matches!(receiver.try_recv(), Err(TryRecvError::Empty)));
}

#[test]
fn startup_resume_survives_unread_progress_exactly_once() {
    let dir = Fixture::new();
    media(&dir, "movie.mp4", 2);
    let worker = start_review(&dir);
    let mut state = worker.state.clone();
    let point = (state.current.as_ref().unwrap().token, 12.5);
    let (mut library, _requests, updates) = library_channels(Snapshot::default(), 1);
    state.resume = Some(point);
    updates.send(state.clone(), true).unwrap();
    state.resume = None;
    updates.send(state.clone(), false).unwrap();
    assert_eq!(library.poll(), (true, Some(point)));
    assert!(!library.busy());
    updates.send(state, false).unwrap();
    assert_eq!(library.poll(), (false, None));
}

#[test]
fn returning_to_the_same_preview_before_a_poll_still_reloads_it() {
    let dir = Fixture::new();
    let worker = review(&dir);
    let (mut library, _requests, updates) = library_channels(worker.state.clone(), 0);
    updates.send(worker.state.clone(), false).unwrap();
    updates.send(Snapshot::default(), false).unwrap();
    updates.send(worker.state.clone(), false).unwrap();
    assert!(library.poll().0);
    assert!(!library.poll().0);
}

#[test]
fn a_worker_error_replaces_unread_progress_and_survives_disconnect() {
    let (mut library, _requests, updates) = library_channels(Snapshot::default(), 1);
    updates.send(Snapshot::default(), true).unwrap();
    let failure = Snapshot {
        error: Some("Catalog unavailable".into()),
        ..Snapshot::default()
    };
    updates.send(failure, true).unwrap();
    drop(updates);
    library.poll();
    assert!(library.failed);
    assert_eq!(library.state.error.as_deref(), Some("Catalog unavailable"));
}

fn library_channels(state: Snapshot, pending: usize) -> (Library, Receiver<Command>, UpdateSender) {
    let (commands, requests) = mpsc::channel();
    let (updates, receiver) = update_channel(egui::Context::default());
    let library = Library {
        state,
        pending,
        failed: false,
        commands,
        updates: receiver,
        playback_busy: Arc::default(),
    };
    (library, requests, updates)
}

#[test]
fn filters_keep_a_matching_preview_and_survive_reopening() {
    let dir = Fixture::new();
    let video = media(&dir, "movie.mp4", 3);
    let mut worker = review(&dir);
    let before = worker.state.clone();
    let videos = ReviewFilters::parse(Some(MediaKind::Video), "", "", false).unwrap();
    filter(&mut worker, videos);
    assert_eq!(worker.state.preview(), before.preview());
    assert_eq!(worker.state.remaining, 1);
    assert_eq!(worker.state.found, 3);
    assert!(worker.scan.is_none());
    worker.handle(Command::Sort(Sort::Path)).unwrap();
    worker.handle(Command::Show(Page::Folders)).unwrap();
    worker.handle(Command::Refresh).unwrap();
    worker.update_snapshot().unwrap();
    worker.handle(Command::Show(Page::Review)).unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.preview(), before.preview());
    finish(&mut worker);
    assert_eq!(worker.state.filters, videos);
    assert_eq!(worker.state.remaining, 1);
    assert_eq!(path(&worker), video.path);
    drop(worker);

    let reopened = open(&dir);
    assert_eq!(reopened.state.filters, videos);
    assert_eq!(reopened.state.remaining, 1);
    assert_eq!(reopened.state.sort, Sort::Path);
}

#[test]
fn filtering_out_the_preview_restarts_in_order_without_deciding_it() {
    let dir = Fixture::new();
    let video = media(&dir, "movie.mp4", 3);
    let mut worker = review(&dir);
    worker.handle(Command::Sort(Sort::Path)).unwrap();
    let images = ReviewFilters::parse(Some(MediaKind::Image), "", "", false).unwrap();
    filter(&mut worker, images);
    assert!(path(&worker).ends_with("one.jpg"));
    assert_eq!(worker.state.remaining_bytes, 3);
    assert!(worker.state.undo.is_none());
    act(&mut worker, Action::Next);
    assert!(path(&worker).ends_with("two.jpg"));
    decide(&mut worker, Decision::Keep);
    assert!(path(&worker).ends_with("one.jpg"));
    decide(&mut worker, Decision::Skip);
    assert!(worker.state.current.is_none());
    assert_eq!(worker.state.skipped, 1);
    assert_eq!(worker.state.remaining_bytes, 0);
    filter(&mut worker, ReviewFilters::default());
    assert_eq!(path(&worker), video.path);
    assert_eq!(worker.state.remaining, 1);
    assert_eq!(worker.state.remaining_bytes, 3);
}

#[test]
fn undo_outside_the_filter_is_a_single_explicit_correction() {
    let dir = Fixture::new();
    let video = media(&dir, "movie.mp4", 3);
    let mut worker = review(&dir);
    decide(&mut worker, Decision::Keep);
    let images = ReviewFilters::parse(Some(MediaKind::Image), "", "", false).unwrap();
    filter(&mut worker, images);
    act(&mut worker, Action::Undo);
    assert_eq!(path(&worker), video.path);
    assert_eq!(worker.state.remaining, 2);
    act(&mut worker, Action::Next);
    assert!(path(&worker).ends_with("two.jpg"));
    act(&mut worker, Action::Previous);
    assert!(path(&worker).ends_with("two.jpg"));
    assert_eq!(worker.state.kept, 0);
}

#[test]
fn next_returns_to_the_filtered_skip_pass_after_undoing_a_hidden_file() {
    let dir = Fixture::new();
    let image = media(&dir, "photo.jpg", 2);
    let video = media(&dir, "clip.mp4", 1);
    let mut worker = start_review(&dir);
    decide(&mut worker, Decision::Skip);
    decide(&mut worker, Decision::Keep);
    let images = ReviewFilters::parse(Some(MediaKind::Image), "", "", false).unwrap();
    filter(&mut worker, images);
    act(&mut worker, Action::ReviewSkipped);
    act(&mut worker, Action::Undo);
    assert_eq!(path(&worker), video.path);
    act(&mut worker, Action::Next);
    assert_eq!(path(&worker), image.path);
}

#[test]
fn clearing_filters_in_a_skipped_pass_reveals_earlier_undecided_files() {
    let dir = Fixture::new();
    let video = media(&dir, "movie.mp4", 2);
    let image = media(&dir, "photo.jpg", 1);
    let mut worker = start_review(&dir);
    assert_eq!(path(&worker), video.path);
    let images = ReviewFilters::parse(Some(MediaKind::Image), "", "", false).unwrap();
    filter(&mut worker, images);
    decide(&mut worker, Decision::Skip);
    act(&mut worker, Action::ReviewSkipped);
    filter(&mut worker, ReviewFilters::default());
    assert_eq!(path(&worker), image.path);
    assert_eq!(worker.state.remaining, 2);
    assert_eq!(worker.state.remaining_bytes, 3);
    act(&mut worker, Action::Next);
    assert_eq!(path(&worker), video.path);
}

#[test]
fn filters_hide_skipped_history_without_readmitting_a_reskip() {
    let dir = Fixture::new();
    media(&dir, "first.jpg", 4);
    media(&dir, "hidden.mov", 3);
    media(&dir, "last.jpg", 2);
    let mut worker = start_review(&dir);
    for _ in 0..3 {
        decide(&mut worker, Decision::Skip);
    }
    assert_eq!(worker.state.remaining_bytes, 0);
    act(&mut worker, Action::ReviewSkipped);
    assert_eq!(worker.state.remaining_bytes, 9);
    act(&mut worker, Action::Next);
    act(&mut worker, Action::Next);
    let images = ReviewFilters::parse(Some(MediaKind::Image), "", "", false).unwrap();
    filter(&mut worker, images);
    assert_eq!((worker.state.remaining, worker.state.skipped), (2, 2));
    assert_eq!(worker.state.remaining_bytes, 6);
    act(&mut worker, Action::Previous);
    assert!(path(&worker).ends_with("first.jpg"));
    decide(&mut worker, Decision::Skip);
    assert!(path(&worker).ends_with("last.jpg"));
    assert_eq!(worker.state.remaining, 1);
    assert_eq!(worker.state.remaining_bytes, 2);
    decide(&mut worker, Decision::Keep);
    assert!(worker.state.current.is_none());
    assert_eq!(worker.state.skipped, 1);
    filter(&mut worker, ReviewFilters::default());
    assert!(worker.state.current.is_none());
    act(&mut worker, Action::ReviewSkipped);
    assert!(path(&worker).ends_with("hidden.mov"));
}

fn filter(worker: &mut Worker, filters: ReviewFilters) {
    worker.handle(Command::Filter(filters)).unwrap();
    worker.update_snapshot().unwrap();
}

#[test]
fn sorting_replaces_both_neighbors_without_changing_the_preview_or_undo() {
    let dir = Fixture::new();
    let a = media(&dir, "a.jpg", 4);
    let b = media(&dir, "b.jpg", 2);
    let c = media(&dir, "c.jpg", 3);
    let d = media(&dir, "d.jpg", 1);
    let mut worker = start_review(&dir);
    assert_eq!(path(&worker), a.path);
    decide(&mut worker, Decision::Keep);
    assert_eq!(path(&worker), c.path);
    act(&mut worker, Action::Next);
    assert_eq!(path(&worker), b.path);
    act(&mut worker, Action::Previous);
    assert_eq!(path(&worker), c.path);

    let before_sort = worker.state.clone();
    worker.handle(Command::Sort(Sort::Path)).unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.preview(), before_sort.preview());
    for (action, expected) in [
        (Action::Next, &d),
        (Action::Next, &d),
        (Action::Previous, &c),
        (Action::Previous, &b),
        (Action::Previous, &a),
        (Action::Previous, &a),
    ] {
        act(&mut worker, action);
        assert_eq!(path(&worker), expected.path);
    }
    assert_eq!(worker.state.undo, before_sort.undo);

    worker.handle(Command::Sort(Sort::Largest)).unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(path(&worker), a.path);
    act(&mut worker, Action::Next);
    assert_eq!(path(&worker), c.path);
}

#[test]
fn sorting_during_a_skipped_pass_keeps_skip_order_even_after_browsing() {
    let dir = Fixture::new();
    let first = media(&dir, "a.jpg", 3);
    let second = media(&dir, "b.jpg", 2);
    let third = media(&dir, "c.jpg", 1);
    let mut worker = start_review(&dir);
    act(&mut worker, Action::Next);
    act(&mut worker, Action::Next);
    for expected in [&third, &first, &second] {
        assert_eq!(path(&worker), expected.path);
        decide(&mut worker, Decision::Skip);
    }
    act(&mut worker, Action::ReviewSkipped);
    assert_eq!(path(&worker), third.path);
    worker.handle(Command::Sort(Sort::Path)).unwrap();
    act(&mut worker, Action::Next);
    assert_eq!(path(&worker), first.path);
    act(&mut worker, Action::Previous);
    assert_eq!(path(&worker), third.path);
}

#[test]
fn sorted_browsing_includes_an_unseen_predecessor_and_updates_for_new_batches() {
    let dir = Fixture::new();
    let first = media(&dir, "a.jpg", 2);
    let middle = media(&dir, "c.jpg", 3);
    let last = media(&dir, "e.jpg", 1);
    let mut worker = start_review(&dir);
    worker.handle(Command::Sort(Sort::Path)).unwrap();
    act(&mut worker, Action::Previous);
    assert_eq!(path(&worker), first.path);
    act(&mut worker, Action::Next);
    assert_eq!(path(&worker), middle.path);

    let before = media(&dir, "b.jpg", 1);
    let after = media(&dir, "d.jpg", 1);
    worker
        .receive(Batch::Files(vec![before.clone(), after.clone()]))
        .unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(path(&worker), middle.path);
    act(&mut worker, Action::Previous);
    assert_eq!(path(&worker), before.path);
    act(&mut worker, Action::Next);
    act(&mut worker, Action::Next);
    assert_eq!(path(&worker), after.path);
    act(&mut worker, Action::Previous);
    assert_eq!(path(&worker), middle.path);
    fs::remove_file(after.path).unwrap();
    act(&mut worker, Action::Next);
    assert_eq!(path(&worker), last.path);
}

#[test]
fn sorted_browsing_includes_a_kept_file_only_during_its_review_session() {
    let dir = Fixture::new();
    let first = media(&dir, "a.jpg", 2);
    let kept = media(&dir, "b.jpg", 3);
    let last = media(&dir, "c.jpg", 1);
    let mut worker = start_review(&dir);
    assert_eq!(path(&worker), kept.path);
    decide(&mut worker, Decision::Keep);
    assert_eq!(path(&worker), first.path);
    worker.handle(Command::Sort(Sort::Path)).unwrap();
    act(&mut worker, Action::Next);
    assert_eq!(path(&worker), kept.path);
    assert_eq!(
        worker.state.current.as_ref().unwrap().token.decision(),
        Some(Decision::Keep)
    );
    drop(worker);

    let mut worker = open(&dir);
    assert_eq!(worker.state.sort, Sort::Path);
    if !kept.reliable {
        return;
    }
    assert_eq!(worker.state.kept, 1);
    assert_eq!(path(&worker), first.path);
    worker.handle(Command::Sort(Sort::Largest)).unwrap();
    worker.handle(Command::Sort(Sort::Path)).unwrap();
    act(&mut worker, Action::Next);
    assert_eq!(path(&worker), last.path);
}

#[test]
fn keeping_after_browsing_continues_forward_then_wraps_to_pending_files() {
    let dir = Fixture::new();
    let files: Vec<_> = (1..=6)
        .map(|number| media(&dir, &format!("{number}.jpg"), 7 - number).path)
        .collect();
    let mut worker = start_review(&dir);
    assert_eq!(worker.state.sort, Sort::Largest);
    assert_eq!(path(&worker), files[0]);
    for next in &files[1..4] {
        act(&mut worker, Action::Next);
        assert_eq!(path(&worker), next);
    }
    assert_eq!(worker.state.remaining, 6);
    assert!(worker.state.undo.is_none());

    let fourth = worker.state.current.as_ref().unwrap().token;
    decide(&mut worker, Decision::Keep);
    assert_eq!(path(&worker), files[4]);
    let kept = worker.state.undo.unwrap();
    assert_eq!(kept.id, fourth.id);
    assert_eq!(kept.decision(), Some(Decision::Keep));
    decide(&mut worker, Decision::Keep);
    assert_eq!(path(&worker), files[5]);
    decide(&mut worker, Decision::Keep);
    assert_eq!(path(&worker), files[0]);
    assert_eq!(worker.state.remaining, 3);
}

#[test]
fn folder_decision_scope_ignores_review_filters_and_continues_from_the_origin() {
    let dir = Fixture::new();
    let album = dir.0.join("album");
    let excluded = album.join("private");
    fs::create_dir_all(album.join("nested")).unwrap();
    fs::create_dir(&excluded).unwrap();
    media(&dir, "deferred.jpg", 14);
    media(&dir, "before.mp4", 13);
    media(&dir, "album/kept.mp4", 12);
    media(&dir, "album/deleted.mp4", 11);
    let skipped = media(&dir, "album/skipped.jpg", 9);
    let origin = media(&dir, "album/current.mp4", 8);
    let after = media(&dir, "after.mp4", 7);
    let nested = media(&dir, "album/nested/photo.jpg", 3);
    let peer = media(&dir, "album/photo.jpg", 2);
    media(&dir, "album/private/hidden.jpg", 1);
    let mut worker = start_review(&dir);
    worker
        .handle(Command::Add {
            paths: vec![excluded],
            exclude: true,
        })
        .unwrap();
    finish(&mut worker);
    decide(&mut worker, Decision::Skip);
    act(&mut worker, Action::Next);
    decide(&mut worker, Decision::Keep);
    decide(&mut worker, Decision::Delete);
    assert_eq!(path(&worker), skipped.path);
    decide(&mut worker, Decision::Skip);
    let original_skips = worker.catalog.saved(Decision::Skip, 0, 3).unwrap();
    let images_hidden = ReviewFilters::parse(Some(MediaKind::Video), ".000007", "", false).unwrap();
    filter(&mut worker, images_hidden);
    assert_eq!(path(&worker), origin.path);
    let token = worker.state.current.as_ref().unwrap().token;

    let direct = prepare_folder(&mut worker, Decision::Keep, false);
    assert_eq!(direct.origin, token);
    assert_eq!(direct.folder, album);
    assert_eq!(direct.decision, Decision::Keep);
    assert!(!direct.recursive);
    assert_eq!((direct.files.len(), direct.bytes), (3, 19));
    assert!(direct.files.contains(&original_skips[1].token));
    assert!(
        direct
            .files
            .iter()
            .any(|token| { worker.catalog.lookup(*token).unwrap().unwrap().path == peer.path })
    );
    worker.handle(Command::CancelFolder).unwrap();
    worker.update_snapshot().unwrap();
    assert!(worker.state.folder_decision.is_none());
    assert_eq!(worker.state.kept, 1);
    assert_eq!(worker.catalog.saved_skips().unwrap(), 2);
    assert_eq!(path(&worker), origin.path);

    let recursive = prepare_folder(&mut worker, Decision::Keep, true);
    assert!(recursive.recursive);
    assert_eq!((recursive.files.len(), recursive.bytes), (4, 22));
    assert!(
        recursive
            .files
            .iter()
            .any(|token| { worker.catalog.lookup(*token).unwrap().unwrap().path == nested.path })
    );
    worker.handle(Command::ConfirmFolder(recursive)).unwrap();
    worker.update_snapshot().unwrap();
    assert!(worker.state.folder_decision.is_none());
    assert_eq!(worker.state.kept, 5);
    assert_eq!(worker.state.rejected, 1);
    assert_eq!(worker.catalog.saved_skips().unwrap(), 1);
    assert_eq!(path(&worker), after.path);

    act(&mut worker, Action::Undo);
    assert_eq!(path(&worker), origin.path);
    assert_eq!(worker.state.kept, 1);
    assert_eq!(worker.state.rejected, 1);
    let restored = worker.catalog.saved(Decision::Skip, 0, 3).unwrap();
    assert!(
        restored
            .iter()
            .map(|row| row.token)
            .eq(original_skips.iter().map(|row| row.token))
    );
}

#[test]
fn folder_skip_moves_existing_skips_to_the_back_and_undo_restores_their_order() {
    let dir = Fixture::new();
    fs::create_dir(dir.0.join("album")).unwrap();
    media(&dir, "album/first.jpg", 6);
    let outside = media(&dir, "elsewhere.jpg", 5);
    media(&dir, "album/current.jpg", 4);
    let after = media(&dir, "next.jpg", 1);
    let mut worker = start_review(&dir);
    decide(&mut worker, Decision::Skip);
    decide(&mut worker, Decision::Skip);
    let before = worker.catalog.saved(Decision::Skip, 0, 3).unwrap();
    let prepared = prepare_folder(&mut worker, Decision::Skip, false);
    worker.handle(Command::ConfirmFolder(prepared)).unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(path(&worker), after.path);
    let skipped = worker.catalog.saved(Decision::Skip, 0, 4).unwrap();
    assert_eq!(skipped.len(), 3);
    assert_eq!(skipped[0].file.path, outside.path);

    act(&mut worker, Action::Undo);
    let restored = worker.catalog.saved(Decision::Skip, 0, 4).unwrap();
    assert!(
        restored
            .iter()
            .map(|row| row.token)
            .eq(before.iter().map(|row| row.token))
    );
}

#[test]
fn folder_confirmation_refuses_a_replaced_preview_or_changed_member() {
    let dir = Fixture::new();
    fs::create_dir(dir.0.join("album")).unwrap();
    let peer = media(&dir, "album/peer.jpg", 1);
    let origin = media(&dir, "album/current.jpg", 2);
    let mut worker = start_review(&dir);
    let stale = prepare_folder(&mut worker, Decision::Delete, false);
    let _ = prepare_folder(&mut worker, Decision::Delete, true);
    assert!(worker.handle(Command::ConfirmFolder(stale)).is_err());
    assert_eq!(path(&worker), origin.path);
    assert!(worker.catalog.undo_target().unwrap().is_none());

    let current = prepare_folder(&mut worker, Decision::Delete, true);
    fs::write(&peer.path, b"replacement").unwrap();
    assert!(worker.handle(Command::ConfirmFolder(current)).is_err());
    assert!(
        worker
            .catalog
            .saved(Decision::Delete, 0, 2)
            .unwrap()
            .is_empty()
    );
    assert!(worker.catalog.undo_target().unwrap().is_none());
    assert_eq!(fs::read(origin.path).unwrap(), [0; 2]);
    assert_eq!(fs::read(peer.path).unwrap(), b"replacement");
}

fn prepare_folder(worker: &mut Worker, decision: Decision, recursive: bool) -> Arc<PreparedFolder> {
    let origin = worker.state.current.as_ref().unwrap().token;
    worker
        .handle(Command::PrepareFolder(origin, decision, recursive))
        .unwrap();
    worker.update_snapshot().unwrap();
    Arc::clone(worker.state.folder_decision.as_ref().unwrap())
}

#[test]
fn kept_video_is_only_in_correction_history_and_stays_out_of_the_reopened_queue() {
    let dir = Fixture::new();
    let first = media(&dir, "first.mp4", 3);
    let kept = media(&dir, "kept.mp4", 2);
    let last = media(&dir, "last.mp4", 1);
    let mut worker = start_review(&dir);
    act(&mut worker, Action::Next);
    assert_eq!(path(&worker), kept.path);
    decide(&mut worker, Decision::Keep);
    assert_eq!(worker.state.remaining, 2);
    assert_eq!(worker.state.kept, 1);
    act(&mut worker, Action::Previous);
    assert_eq!(path(&worker), kept.path);
    assert_eq!(
        worker.state.current.as_ref().unwrap().token.decision(),
        Some(Decision::Keep)
    );
    act(&mut worker, Action::Next);
    assert_eq!(path(&worker), last.path);
    drop(worker);

    let mut worker = open(&dir);
    if !kept.reliable {
        assert_eq!(worker.state.remaining, 3);
        return;
    }
    assert_eq!(worker.state.kept, 1);
    assert_eq!(path(&worker), first.path);
    act(&mut worker, Action::Next);
    assert_eq!(path(&worker), last.path);
    decide(&mut worker, Decision::Keep);
    assert_eq!(path(&worker), first.path);
    decide(&mut worker, Decision::Keep);
    assert!(worker.state.current.is_none());
    assert_eq!(worker.state.remaining, 0);
}

#[test]
fn deciding_after_going_back_offers_the_visited_undecided_successor() {
    for decision in [Decision::Delete, Decision::Skip] {
        let dir = Fixture::new();
        media(&dir, "first.jpg", 3);
        let second = media(&dir, "second.jpg", 2);
        let third = media(&dir, "third.jpg", 1);
        let mut worker = start_review(&dir);
        act(&mut worker, Action::Next);
        act(&mut worker, Action::Next);
        assert_eq!(path(&worker), third.path);
        act(&mut worker, Action::Previous);
        assert_eq!(path(&worker), second.path);

        decide(&mut worker, decision);
        assert_eq!(path(&worker), third.path, "{decision:?}");
    }
}

#[test]
fn queue_position_counts_only_matching_pending_files_in_the_active_order() {
    let dir = Fixture::new();
    media(&dir, "movie.mp4", 3);
    let mut worker = review(&dir);
    assert_eq!(worker.state.queue_position, Some(1));
    act(&mut worker, Action::Next);
    assert_eq!(worker.state.queue_position, Some(2));
    filter(
        &mut worker,
        ReviewFilters::parse(Some(MediaKind::Image), "", "", false).unwrap(),
    );
    assert_eq!(worker.state.queue_position, Some(1));
    assert_eq!(worker.state.remaining, 2);
    worker.handle(Command::Sort(Sort::Path)).unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.queue_position, Some(2));
    act(&mut worker, Action::Random);
    assert_eq!(worker.state.queue_position, Some(1));
    decide(&mut worker, Decision::Keep);
    assert_eq!(worker.state.queue_position, Some(1));
    assert_eq!(worker.state.remaining, 1);
    act(&mut worker, Action::Previous);
    assert_eq!(worker.state.queue_position, None);
    act(&mut worker, Action::Undo);
    assert_eq!(worker.state.queue_position, Some(1));
    assert_eq!(worker.state.remaining, 2);
}

#[test]
fn queue_position_tracks_an_active_skipped_pass_without_readmitting_reskips() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    decide(&mut worker, Decision::Skip);
    assert_eq!(worker.state.queue_position, Some(1));
    assert_eq!(worker.state.skipped, 1);
    decide(&mut worker, Decision::Skip);
    assert!(worker.state.queue_position.is_none());
    act(&mut worker, Action::ReviewSkipped);
    assert_eq!(worker.state.queue_position, Some(1));
    act(&mut worker, Action::Next);
    assert_eq!(worker.state.queue_position, Some(2));
    decide(&mut worker, Decision::Skip);
    assert_eq!(worker.state.queue_position, Some(1));
    assert_eq!(worker.state.remaining, 1);
}

#[test]
fn first_after_random_follows_the_filtered_sort_and_preserves_undo() {
    let dir = Fixture::new();
    media(&dir, "0.mov", 1);
    media(&dir, "a.jpg", 4);
    let first = media(&dir, "b.jpg", 3);
    let second = media(&dir, "c.jpg", 2);
    let mut worker = start_review(&dir);
    worker.handle(Command::Sort(Sort::Path)).unwrap();
    filter(
        &mut worker,
        ReviewFilters::parse(Some(MediaKind::Image), "", "", false).unwrap(),
    );
    decide(&mut worker, Decision::Keep);
    let undo = worker.state.undo;
    assert_eq!(path(&worker), first.path);
    act(&mut worker, Action::Random);
    assert_eq!(path(&worker), second.path);
    act(&mut worker, Action::First);
    assert_eq!(path(&worker), first.path);
    assert_eq!(worker.state.queue_position, Some(1));
    assert_eq!(worker.state.remaining, 2);
    assert_eq!(worker.state.undo, undo);
    act(&mut worker, Action::Next);
    assert_eq!(path(&worker), second.path);
}

#[test]
fn first_uses_skip_order_and_respects_the_current_pass_cutoff() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    let first = path(&worker).to_owned();
    decide(&mut worker, Decision::Skip);
    let second = path(&worker).to_owned();
    decide(&mut worker, Decision::Skip);
    act(&mut worker, Action::First);
    assert_eq!(path(&worker), first);
    decide(&mut worker, Decision::Skip);
    act(&mut worker, Action::First);
    assert_eq!(path(&worker), second);
    assert_eq!(worker.state.remaining, 1);
}

#[test]
fn random_jump_preserves_the_filtered_queue_and_its_neighbors() {
    let dir = Fixture::new();
    media(&dir, "hidden.mov", 1);
    let first = media(&dir, "a.jpg", 2);
    let second = media(&dir, "b.jpg", 3);
    let mut worker = start_review(&dir);
    worker.handle(Command::Sort(Sort::Path)).unwrap();
    filter(
        &mut worker,
        ReviewFilters::parse(Some(MediaKind::Image), "", "", false).unwrap(),
    );
    assert_eq!(path(&worker), second.path);
    act(&mut worker, Action::Random);
    assert_eq!(path(&worker), first.path);
    assert_eq!(worker.state.remaining, 2);
    assert_eq!(worker.state.undo, None);
    act(&mut worker, Action::Next);
    assert_eq!(path(&worker), second.path);
    act(&mut worker, Action::Previous);
    assert_eq!(path(&worker), first.path);
    decide(&mut worker, Decision::Keep);
    assert_eq!(path(&worker), second.path);
    act(&mut worker, Action::Random);
    assert_eq!(path(&worker), second.path);
}

#[test]
fn random_excludes_skips_until_only_skips_remain_and_keeps_their_order() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    let first = path(&worker).to_owned();
    decide(&mut worker, Decision::Skip);
    let second = path(&worker).to_owned();
    act(&mut worker, Action::Random);
    assert_eq!(path(&worker), second);
    decide(&mut worker, Decision::Skip);
    let undo = worker.state.undo;
    assert!(worker.state.current.is_none());
    act(&mut worker, Action::Random);
    if path(&worker) == first {
        act(&mut worker, Action::Random);
    }
    assert_eq!(path(&worker), second);
    act(&mut worker, Action::Previous);
    assert_eq!(path(&worker), first);
    act(&mut worker, Action::Next);
    assert_eq!(path(&worker), second);
    assert_eq!(worker.state.undo, undo);
    assert_eq!(worker.state.skipped, 2);
    assert_eq!(worker.state.remaining, 2);
}

#[test]
fn random_never_readmits_a_reskip_to_the_current_pass() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    decide(&mut worker, Decision::Skip);
    decide(&mut worker, Decision::Skip);
    act(&mut worker, Action::ReviewSkipped);
    decide(&mut worker, Decision::Skip);
    let remaining = path(&worker).to_owned();
    act(&mut worker, Action::Random);
    assert_eq!(path(&worker), remaining);
    assert_eq!(worker.state.remaining, 1);
}

#[test]
fn resume_restores_the_same_video_before_scanning_and_after_switching_tabs() {
    let dir = Fixture::new();
    let video = media(&dir, "movie.mp4", 2);
    if !video.reliable {
        return;
    }
    media(&dir, "other.mp4", 5);
    let mut worker = start_review(&dir);
    act(&mut worker, Action::Next);
    let token = worker.state.current.as_ref().unwrap().token;
    assert_eq!(path(&worker), video.path);
    worker.handle(Command::Show(Page::Kept)).unwrap();
    worker
        .handle(Command::Shutdown(Some((token, 12.5)), None))
        .unwrap();
    drop(worker);

    media(&dir, "largest.mp4", 7);
    let mut worker = Worker::new(Catalog::open(&dir.database()).unwrap()).unwrap();
    assert!(worker.state.scanning);
    assert_eq!(worker.state.page, Page::Kept);
    assert!(worker.state.preview().is_none());
    assert_eq!(worker.state.resume, Some((token, 12.5)));
    worker.handle(Command::Show(Page::Review)).unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(path(&worker), video.path);
    finish(&mut worker);
    assert_eq!(path(&worker), video.path);
    act(&mut worker, Action::Previous);
    assert_eq!(path(&worker), dir.0.join("other.mp4"));
}

#[test]
fn resume_discards_a_replaced_or_missing_preview_and_its_position() {
    for replacement in [true, false] {
        let dir = Fixture::new();
        let video = media(&dir, "movie.mp4", 2);
        media(&dir, "other.mp4", 5);
        let mut worker = start_review(&dir);
        act(&mut worker, Action::Next);
        let token = worker.state.current.as_ref().unwrap().token;
        worker
            .handle(Command::Shutdown(Some((token, 11.0)), None))
            .unwrap();
        drop(worker);
        fs::remove_file(video.path).unwrap();
        if replacement {
            media(&dir, "movie.mp4", 3);
        }
        let worker = open(&dir);
        assert_eq!(path(&worker), dir.0.join("other.mp4"));
        assert!(worker.state.resume.is_none());
    }
}

#[test]
fn resume_never_reopens_a_kept_correction_or_a_filtered_preview() {
    for kept in [false, true] {
        let dir = Fixture::new();
        media(&dir, "other.mp4", 4);
        let mut worker = review(&dir);
        let token = worker.state.current.as_ref().unwrap().token;
        if kept {
            decide(&mut worker, Decision::Keep);
            act(&mut worker, Action::Previous);
        } else {
            let images = ReviewFilters::parse(Some(MediaKind::Image), "", "", false).unwrap();
            worker.handle(Command::Filter(images)).unwrap();
        }
        worker
            .handle(Command::Shutdown(Some((token, 11.0)), None))
            .unwrap();
        drop(worker);
        let worker = open(&dir);
        if !kept || Observation::read(path(&worker)).unwrap().reliable {
            assert_eq!(path(&worker), dir.0.join("two.jpg"));
        }
        assert!(worker.state.resume.is_none());
    }
}

#[test]
fn resume_preserves_the_skipped_pass_cutoff() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    if !Observation::read(path(&worker)).unwrap().reliable {
        return;
    }
    decide(&mut worker, Decision::Skip);
    decide(&mut worker, Decision::Skip);
    act(&mut worker, Action::ReviewSkipped);
    decide(&mut worker, Decision::Skip);
    let current = path(&worker).to_owned();
    worker.handle(Command::Shutdown(None, None)).unwrap();
    drop(worker);
    let mut worker = open(&dir);
    assert_eq!(path(&worker), current);
    decide(&mut worker, Decision::Keep);
    assert!(worker.state.current.is_none());
    assert_eq!(worker.state.skipped, 1);
}

#[test]
fn resume_opens_rejected_without_restoring_selection_or_inspection() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    decide(&mut worker, Decision::Delete);
    worker.handle(Command::Show(Page::Rejected)).unwrap();
    worker
        .handle(Command::Select(Selection::All, true))
        .unwrap();
    worker.update_snapshot().unwrap();
    if worker.state.selection.selected > 0 {
        worker.handle(Command::Inspect).unwrap();
        finish_inspection(&mut worker);
    }
    worker.handle(Command::Shutdown(None, None)).unwrap();
    drop(worker);
    let worker = open(&dir);
    assert_eq!(worker.state.page, Page::Rejected);
    assert_eq!(worker.state.selection.selected, 0);
    assert!(worker.state.inspection.is_none());
}

#[test]
fn closing_the_window_saves_the_current_video_through_the_worker_channel() {
    let dir = Fixture::new();
    let video = media(&dir, "movie.mp4", 2);
    if !video.reliable {
        return;
    }
    media(&dir, "other.mp4", 5);
    let mut worker = start_review(&dir);
    decide(&mut worker, Decision::Keep);
    let token = worker.state.current.as_ref().unwrap().token;
    let (library, requests, updates) = library_channels(worker.state.clone(), 0);
    let thread = thread::spawn(move || {
        worker.run(&requests, &updates).unwrap();
    });
    library.shutdown(Some((token, 12.5)), None);
    thread.join().unwrap();
    media(&dir, "new.mp4", 7);
    let worker = open(&dir);
    assert_eq!(worker.state.kept, 1);
    assert_eq!(path(&worker), video.path);
    assert_eq!(worker.state.resume, Some((token, 12.5)));
}

#[test]
fn shutdown_drains_busy_snapshots_and_never_uses_an_outgoing_timestamp() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    let outgoing = worker.state.current.as_ref().unwrap().token;
    let (library, requests, updates) = library_channels(worker.state.clone(), 1);
    library
        .commands
        .send(Command::Review(Action::Next, Some(outgoing)))
        .unwrap();
    let thread = thread::spawn(move || {
        worker.run(&requests, &updates).unwrap();
    });
    library.shutdown(Some((outgoing, 42.0)), Some(22.5));
    thread.join().unwrap();
    let worker = open(&dir);
    assert_eq!(worker.state.initial_volume, Some(22.5));
    if Observation::read(path(&worker)).unwrap().reliable {
        assert_eq!(path(&worker), dir.0.join("one.jpg"));
    }
    assert!(worker.state.resume.is_none());
}

#[test]
fn library_volume_survives_mute_and_an_exit_before_settings_load() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    for (enabled, level, expected) in [
        (true, Some(0.0), 0.0),
        (false, Some(38.5), 38.5),
        (true, None, 38.5),
    ] {
        worker.handle(Command::Sound(enabled)).unwrap();
        worker.handle(Command::Shutdown(None, level)).unwrap();
        drop(worker);
        worker = open(&dir);
        assert_eq!(worker.state.sound_enabled, Some(enabled));
        assert_eq!(worker.state.initial_volume, Some(expected));
    }
}

#[test]
fn library_sound_starts_off_and_remembers_both_choices() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    assert_eq!(worker.state.sound_enabled, Some(false));
    for enabled in [true, false] {
        worker.handle(Command::Sound(enabled)).unwrap();
        worker.update_snapshot().unwrap();
        assert_eq!(worker.state.sound_enabled, Some(enabled));
        drop(worker);
        worker = open(&dir);
        assert_eq!(worker.state.sound_enabled, Some(enabled));
    }
}

#[test]
fn saved_grid_view_is_shared_across_tabs_and_restarts() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    worker.handle(Command::Show(Page::Skipped)).unwrap();
    worker.handle(Command::GridView(true)).unwrap();
    worker.handle(Command::Show(Page::Rejected)).unwrap();
    worker.update_snapshot().unwrap();
    assert!(worker.state.grid_view);
    drop(worker);

    let mut worker = open(&dir);
    worker.handle(Command::Show(Page::Kept)).unwrap();
    worker.update_snapshot().unwrap();
    assert!(worker.state.grid_view);
    worker.handle(Command::GridView(false)).unwrap();
    drop(worker);
    assert!(!open(&dir).state.grid_view);
}

#[test]
fn skipped_tab_browses_by_path_without_starting_a_pass() {
    let dir = Fixture::new();
    media(&dir, "z.jpg", 3);
    let mut worker = review(&dir);
    let first = path(&worker).to_owned();
    decide(&mut worker, Decision::Skip);
    let second = path(&worker).to_owned();
    decide(&mut worker, Decision::Skip);
    let current = path(&worker).to_owned();
    worker.handle(Command::Show(Page::Skipped)).unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.rows.len(), 2);
    assert_eq!(worker.state.rows[0].file.path, second);
    assert_eq!(worker.state.rows[1].file.path, first);
    let token = worker.state.rows[0].token;
    assert!(worker.external_file(Page::Skipped, token, &second).is_ok());
    assert!(worker.handle(Command::Reset(token, first)).is_err());
    worker.handle(Command::Show(Page::Review)).unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(worker.pass, None);
    assert_eq!(path(&worker), current);
    assert_eq!(worker.state.remaining, 1);
}

#[test]
fn returning_a_skip_to_review_can_be_undone() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    decide(&mut worker, Decision::Skip);
    worker.handle(Command::Show(Page::Skipped)).unwrap();
    worker.update_snapshot().unwrap();
    let skipped = worker.state.rows[0].clone();
    worker
        .handle(Command::Reset(skipped.token, skipped.file.path))
        .unwrap();
    worker.update_snapshot().unwrap();
    assert!(worker.state.rows.is_empty());
    assert_eq!(worker.state.remaining, 2);
    worker.handle(Command::Show(Page::Review)).unwrap();
    act(&mut worker, Action::Undo);
    worker.handle(Command::Show(Page::Skipped)).unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.rows[0].token, skipped.token);
}

#[test]
fn skipped_tab_pages_all_skips_even_when_review_filters_hide_them() {
    let dir = Fixture::new();
    let total_bytes = (1..=PAGE_SIZE as u64 + 1).sum::<u64>();
    for index in 0..=PAGE_SIZE {
        media(&dir, &format!("{index:03}.jpg"), index + 1);
    }
    let mut worker = start_review(&dir);
    for _ in 0..=PAGE_SIZE {
        decide(&mut worker, Decision::Skip);
    }
    drop(worker);
    let mut worker = open(&dir);
    filter(
        &mut worker,
        ReviewFilters::parse(Some(MediaKind::Video), "", "", false).unwrap(),
    );
    worker.handle(Command::Show(Page::Skipped)).unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.skipped, 0);
    assert_eq!(worker.state.saved_bytes, total_bytes);
    assert!(worker.state.has_more);
    worker
        .handle(Command::SavedWindow(PAGE_SIZE..PAGE_SIZE * 2))
        .unwrap();
    worker.update_snapshot().unwrap();
    assert!(!worker.state.has_more);
    assert_eq!(worker.state.rows.len(), 1);
    assert_eq!(worker.state.saved_bytes, total_bytes);
    let last = worker.state.rows[0].clone();
    assert_eq!(last.file.path, dir.0.join(format!("{PAGE_SIZE:03}.jpg")));
    worker
        .handle(Command::Reset(last.token, last.file.path))
        .unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.offset, 0);
    assert_eq!(worker.state.rows.len(), PAGE_SIZE);
    assert_eq!(worker.state.saved_bytes, total_bytes - PAGE_SIZE as u64 - 1);
}

#[test]
fn kept_and_deleted_sizes_cover_every_page_regardless_of_filters() {
    let total_bytes = 2 * (PAGE_SIZE as u64 + 1);
    for (page, decision) in [
        (Page::Kept, Decision::Keep),
        (Page::Rejected, Decision::Delete),
    ] {
        let dir = Fixture::new();
        for index in 0..=PAGE_SIZE {
            media(&dir, &format!("{index}.jpg"), 2);
        }
        let mut worker = start_review(&dir);
        for _ in 0..=PAGE_SIZE {
            decide(&mut worker, decision);
        }
        filter(
            &mut worker,
            ReviewFilters::parse(Some(MediaKind::Video), "", "", false).unwrap(),
        );
        worker.handle(Command::Show(page)).unwrap();
        worker.update_snapshot().unwrap();
        assert_eq!(worker.state.saved_bytes, total_bytes);
        worker
            .handle(Command::SavedWindow(PAGE_SIZE..PAGE_SIZE * 2))
            .unwrap();
        worker.update_snapshot().unwrap();
        assert_eq!(worker.state.rows.len(), 1);
        assert_eq!(worker.state.saved_bytes, total_bytes);
        worker.handle(Command::Show(Page::Review)).unwrap();
        worker.update_snapshot().unwrap();
        assert_eq!(worker.state.saved_bytes, 0);
    }
}

#[test]
fn unskip_selected_spans_pages_and_can_undo_each_available_file() {
    let dir = Fixture::new();
    let main = dir.0.join("main");
    let unchecked = dir.0.join("unchecked");
    fs::create_dir(&main).unwrap();
    fs::create_dir(&unchecked).unwrap();
    let unavailable = media(&dir, "unchecked/photo.jpg", 1);
    if !unavailable.reliable {
        return;
    }
    for index in 0..=PAGE_SIZE {
        media(&dir, &format!("main/{index}.jpg"), index + 2);
    }
    let mut worker = open(&dir);
    worker
        .handle(Command::Add {
            paths: vec![main, unchecked.clone()],
            exclude: false,
        })
        .unwrap();
    finish(&mut worker);
    worker.handle(Command::Show(Page::Review)).unwrap();
    worker.update_snapshot().unwrap();
    for _ in 0..PAGE_SIZE + 2 {
        decide(&mut worker, Decision::Skip);
    }
    let source = worker
        .state
        .sources
        .iter()
        .find(|(source, _)| source.path == unchecked)
        .unwrap()
        .0
        .id;
    worker.handle(Command::Toggle(source, false)).unwrap();
    finish(&mut worker);

    worker.handle(Command::Show(Page::Skipped)).unwrap();
    worker.update_snapshot().unwrap();
    let select = |worker: &mut Worker, index: usize| {
        let row = &worker.state.rows[index];
        worker
            .handle(Command::Saved(SavedAction::File(
                row.token,
                row.file.path.clone(),
                true,
            )))
            .unwrap();
    };
    let first = worker.state.rows[0].token;
    select(&mut worker, 0);
    worker
        .handle(Command::SavedWindow(PAGE_SIZE..PAGE_SIZE * 2))
        .unwrap();
    worker.update_snapshot().unwrap();
    let second = worker.state.rows[0].token;
    assert!(worker.state.rows[0].available);
    assert_eq!(worker.state.rows[1].file.path, unavailable.path);
    assert!(!worker.state.rows[1].available);
    select(&mut worker, 0);
    select(&mut worker, 1);
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.saved_selected, 3);

    worker
        .handle(Command::Saved(SavedAction::ReturnSelected))
        .unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.saved_selected, 0);
    assert_eq!(worker.state.remaining, 2);
    assert_eq!(worker.catalog.saved_skips().unwrap(), PAGE_SIZE - 1);

    worker.handle(Command::Show(Page::Review)).unwrap();
    let mut restored = Vec::new();
    for remaining in [1, 0] {
        act(&mut worker, Action::Undo);
        assert_eq!(worker.state.remaining, remaining);
        restored.push(worker.state.current.as_ref().unwrap().token);
    }
    assert!(restored.contains(&first));
    assert!(restored.contains(&second));
    assert_eq!(worker.catalog.saved_skips().unwrap(), PAGE_SIZE + 1);
}

#[test]
fn skipped_rejects_folder_selection_even_for_a_listed_ancestor() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    decide(&mut worker, Decision::Skip);
    worker.handle(Command::Show(Page::Skipped)).unwrap();
    worker.update_snapshot().unwrap();
    let row = worker.state.rows[0].clone();
    assert!(
        worker
            .handle(Command::Saved(SavedAction::Folder(
                row.token,
                row.file.path,
                dir.0.clone(),
            )))
            .is_err()
    );
    assert_eq!(worker.catalog.saved_selected().unwrap(), 0);
}

#[test]
fn refresh_clears_the_skipped_selection() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    decide(&mut worker, Decision::Skip);
    worker.handle(Command::Show(Page::Skipped)).unwrap();
    worker.update_snapshot().unwrap();
    let row = worker.state.rows[0].clone();
    let select = || Command::Saved(SavedAction::File(row.token, row.file.path.clone(), true));
    worker.handle(select()).unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.saved_selected, 1);

    worker.handle(Command::Refresh).unwrap();
    assert!(worker.handle(select()).is_err());
    finish(&mut worker);
    assert_eq!(worker.state.saved_selected, 0);
    if row.file.reliable {
        assert_eq!(worker.state.rows[0].token, row.token);
        assert!(!worker.state.rows[0].selected);
    }
}

#[test]
fn browsing_skipped_files_preserves_their_skip_positions_and_undo() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    decide(&mut worker, Decision::Skip);
    let first_skip = worker.state.undo.unwrap();
    let second = worker.state.current.as_ref().unwrap().token;
    decide(&mut worker, Decision::Skip);
    let second_skip = worker.state.undo.unwrap();
    act(&mut worker, Action::ReviewSkipped);
    assert_eq!(worker.state.current.as_ref().unwrap().token, first_skip);
    act(&mut worker, Action::Next);
    assert_eq!(worker.state.current.as_ref().unwrap().token, second_skip);
    act(&mut worker, Action::Previous);
    assert_eq!(worker.state.current.as_ref().unwrap().token, first_skip);
    assert_eq!(worker.state.undo, Some(second_skip));
    act(&mut worker, Action::Undo);
    assert_eq!(worker.state.current.as_ref().unwrap().token, second);
}

#[test]
fn skipped_pass_stops_after_reskipping_and_new_files_take_priority() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    let first = path(&worker).to_owned();
    decide(&mut worker, Decision::Skip);
    let second = path(&worker).to_owned();
    decide(&mut worker, Decision::Skip);
    assert!(worker.state.current.is_none());
    act(&mut worker, Action::ReviewSkipped);
    assert_eq!(path(&worker), first);
    let new = media(&dir, "new.png", 1);
    worker.receive(Batch::Files(vec![new.clone()])).unwrap();
    decide(&mut worker, Decision::Skip);
    assert_eq!(path(&worker), new.path);
    decide(&mut worker, Decision::Keep);
    assert_eq!(path(&worker), second);
    decide(&mut worker, Decision::Skip);
    assert!(worker.state.current.is_none());
    assert_eq!(worker.state.skipped, 2);
    act(&mut worker, Action::Undo);
    assert_eq!(path(&worker), second);
    assert_eq!(
        worker.state.current.as_ref().unwrap().token.decision(),
        Some(Decision::Skip)
    );
}

#[test]
fn restart_retains_rejections_skip_order_and_undo() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    let first = path(&worker).to_owned();
    let reliable = Observation::read(&first).unwrap().reliable;
    decide(&mut worker, Decision::Skip);
    let last = path(&worker).to_owned();
    decide(&mut worker, Decision::Delete);
    drop(worker);
    let new = media(&dir, "new.jpg", 1);
    let mut resumed = open(&dir);
    if !reliable {
        assert_eq!(resumed.state.remaining, 3);
        assert!(resumed.state.undo.is_none());
        return;
    }
    assert_eq!(path(&resumed), new.path);
    assert_eq!(resumed.state.rejected, 1);
    assert_eq!(resumed.state.skipped, 1);
    act(&mut resumed, Action::Undo);
    assert_eq!(path(&resumed), last);
    act(&mut resumed, Action::Undo);
    assert_eq!(path(&resumed), first);
    assert_eq!(resumed.state.remaining, 3);
}

#[test]
fn refreshing_respects_new_exclusions_while_preserving_the_other_file() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    // Pin the smallest file so deciding it wraps to the new largest.
    act(&mut worker, Action::Next);
    let hidden = dir.0.join("private");
    fs::create_dir(&hidden).unwrap();
    fs::write(hidden.join("x.jpg"), [0; 20]).unwrap();
    let old = path(&worker).to_owned();
    worker.handle(Command::Refresh).unwrap();
    finish(&mut worker);
    if worker.state.sources[0].1 == Some(Status::Online) {
        assert_eq!(path(&worker), old);
        decide(&mut worker, Decision::Keep);
    }
    assert!(path(&worker).starts_with(&hidden));
    worker
        .handle(Command::Add {
            paths: vec![hidden.clone()],
            exclude: true,
        })
        .unwrap();
    finish(&mut worker);
    assert!(!path(&worker).starts_with(&hidden));
    let exclude = worker
        .state
        .sources
        .iter()
        .find(|(s, _)| s.exclude)
        .unwrap()
        .0
        .id;
    worker.handle(Command::Toggle(exclude, false)).unwrap();
    drop(worker);
    let resumed = open(&dir);
    assert_eq!(path(&resumed), hidden.join("x.jpg"));
}

#[test]
fn saved_windows_overlap_preserve_selection_and_backfill_after_removal() {
    let dir = Fixture::new();
    for index in 0..5 {
        media(&dir, &format!("{index}.jpg"), index + 1);
    }
    let mut worker = start_review(&dir);
    for _ in 0..5 {
        decide(&mut worker, Decision::Keep);
    }
    worker.handle(Command::Show(Page::Kept)).unwrap();
    worker.update_snapshot().unwrap();
    let tokens: Vec<_> = worker.state.rows.iter().map(|row| row.token).collect();
    worker.handle(Command::SavedWindow(0..3)).unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.rows.len(), 3);
    assert!(worker.state.has_more);
    let first = &worker.state.rows[0];
    worker
        .handle(Command::Saved(SavedAction::File(
            first.token,
            first.file.path.clone(),
            true,
        )))
        .unwrap();

    worker.handle(Command::SavedWindow(2..5)).unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.offset, 2);
    assert!(
        worker
            .state
            .rows
            .iter()
            .map(|row| row.token)
            .eq(tokens[2..].iter().copied())
    );
    assert_eq!(worker.state.saved_selected, 1);
    assert!(!worker.state.has_more);

    worker.handle(Command::SavedWindow(4..7)).unwrap();
    worker.update_snapshot().unwrap();
    let last = &worker.state.rows[0];
    worker
        .handle(Command::Reset(last.token, last.file.path.clone()))
        .unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.offset, 1);
    assert!(
        worker
            .state
            .rows
            .iter()
            .map(|row| row.token)
            .eq(tokens[1..4].iter().copied())
    );
    assert!(!worker.state.has_more);

    worker.handle(Command::SavedWindow(0..3)).unwrap();
    worker.update_snapshot().unwrap();
    assert!(worker.state.rows[0].selected);
    assert_eq!(worker.state.saved_selected, 1);
}

#[test]
fn kept_selection_spans_pages_and_can_be_adjusted_before_returning_files() {
    let dir = Fixture::new();
    for index in 0..=PAGE_SIZE {
        media(&dir, &format!("{index}.jpg"), 4);
    }
    let mut worker = start_review(&dir);
    for _ in 0..=PAGE_SIZE {
        decide(&mut worker, Decision::Keep);
    }
    worker.handle(Command::Show(Page::Kept)).unwrap();
    worker.update_snapshot().unwrap();
    let first = worker.state.rows[0].clone();
    worker
        .handle(Command::Saved(SavedAction::Folder(
            first.token,
            first.file.path.clone(),
            dir.0.clone(),
        )))
        .unwrap();
    worker
        .handle(Command::SavedWindow(PAGE_SIZE..PAGE_SIZE * 2))
        .unwrap();
    worker.handle(Command::GridView(true)).unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.saved_selected, PAGE_SIZE + 1);
    let last = worker.state.rows[0].clone();
    assert!(last.selected);
    worker
        .handle(Command::Saved(SavedAction::File(
            last.token,
            last.file.path.clone(),
            false,
        )))
        .unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.saved_selected, PAGE_SIZE);
    worker
        .handle(Command::Saved(SavedAction::ReturnSelected))
        .unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.offset, 0);
    assert_eq!(worker.state.saved_selected, 0);
    assert_eq!(worker.state.kept, 1);
    assert_eq!(worker.state.rows[0].token, last.token);
    assert_eq!(worker.state.remaining, PAGE_SIZE);
    worker.handle(Command::Show(Page::Review)).unwrap();
    act(&mut worker, Action::Undo);
    assert_eq!(worker.state.kept, 2);
    assert_eq!(worker.state.remaining, PAGE_SIZE - 1);
}

#[test]
fn kept_selection_is_bound_to_the_visible_row_and_cleared_on_exit_or_refresh() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    decide(&mut worker, Decision::Keep);
    worker.handle(Command::Show(Page::Kept)).unwrap();
    worker.update_snapshot().unwrap();
    let row = worker.state.rows[0].clone();
    let pick = || Command::Saved(SavedAction::File(row.token, row.file.path.clone(), true));
    assert!(
        worker
            .handle(Command::Saved(SavedAction::File(
                row.token,
                dir.0.join("different.jpg"),
                true,
            )))
            .is_err()
    );
    assert!(
        worker
            .handle(Command::Saved(SavedAction::Folder(
                row.token,
                row.file.path.clone(),
                dir.0.join("unrelated"),
            )))
            .is_err()
    );
    worker.handle(pick()).unwrap();
    worker.handle(Command::Show(Page::Skipped)).unwrap();
    assert!(worker.handle(pick()).is_err());
    worker.handle(Command::Show(Page::Kept)).unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.saved_selected, 0);
    worker.handle(pick()).unwrap();
    worker.handle(Command::Refresh).unwrap();
    assert!(worker.handle(pick()).is_err());
    finish(&mut worker);
    assert_eq!(worker.state.saved_selected, 0);
    worker.handle(pick()).unwrap();
    worker
        .handle(Command::Reset(row.token, row.file.path))
        .unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.saved_selected, 0);
}

#[test]
fn saved_select_only_replaces_selection_across_pages_without_losing_it_on_stale_input() {
    for (page, decision) in [
        (Page::Kept, Decision::Keep),
        (Page::Skipped, Decision::Skip),
        (Page::Rejected, Decision::Delete),
    ] {
        let dir = Fixture::new();
        for index in 0..=PAGE_SIZE {
            media(&dir, &format!("{index}.jpg"), index + 1);
        }
        let mut worker = start_review(&dir);
        for _ in 0..=PAGE_SIZE {
            decide(&mut worker, decision);
        }
        worker.handle(Command::Show(page)).unwrap();
        worker.update_snapshot().unwrap();
        let first = worker.state.rows[0].clone();
        let only = |row: &Saved| Command::SelectOnly(page, row.token, row.file.path.clone());
        let selected = |worker: &Worker| match page {
            Page::Rejected => worker.state.selection.chosen(),
            _ => worker.state.saved_selected,
        };
        worker.handle(only(&first)).unwrap();
        worker
            .handle(Command::SavedWindow(PAGE_SIZE..PAGE_SIZE * 2))
            .unwrap();
        worker.update_snapshot().unwrap();
        let last = worker.state.rows[0].clone();
        let add = if page == Page::Rejected {
            Command::Select(Selection::File(last.token, last.file.path.clone()), true)
        } else {
            Command::Saved(SavedAction::File(last.token, last.file.path.clone(), true))
        };
        worker.handle(add).unwrap();
        worker.update_snapshot().unwrap();
        assert_eq!(selected(&worker), 2);
        assert!(worker.handle(only(&first)).is_err());
        worker.update_snapshot().unwrap();
        assert_eq!(selected(&worker), 2);

        worker.handle(only(&last)).unwrap();
        worker.handle(Command::SavedWindow(0..PAGE_SIZE)).unwrap();
        worker.update_snapshot().unwrap();
        assert_eq!(selected(&worker), 1);
        assert!(!worker.state.rows[0].selected);

        worker.catalog.reset(first.token, &first.file.path).unwrap();
        assert!(worker.handle(only(&first)).is_err());
        worker.update_snapshot().unwrap();
        assert_eq!(selected(&worker), 1);
        assert!(
            worker
                .state
                .rows
                .iter()
                .filter(|row| row.selected)
                .map(|row| row.token)
                .eq([last.token])
        );
    }
}

#[test]
fn duplicate_path_export_includes_unchecked_copies_and_rejects_stale_requests() {
    let dir = Fixture::new();
    let mut worker = with_unchecked_copy(&dir);
    let destination = dir.0.join("copies.txt");
    let export = || {
        Command::ExportPaths(
            PathExport::Duplicates(DuplicateExport::OmitFirst),
            destination.clone(),
        )
    };
    assert!(worker.handle(export()).is_err());
    worker.handle(Command::Show(Page::Folders)).unwrap();
    finish_hashing(&mut worker);
    worker.handle(export()).unwrap();
    let expected = format!("{}\n", dir.0.join("other/copy.jpg").display());
    assert_eq!(fs::read_to_string(&destination).unwrap(), expected);
    worker.handle(Command::Refresh).unwrap();
    assert!(worker.handle(export()).is_err());
    assert_eq!(fs::read_to_string(destination).unwrap(), expected);
}

#[test]
fn saved_path_export_uses_the_whole_tab_order_despite_a_selection() {
    for (page, decision) in [
        (Page::Kept, Decision::Keep),
        (Page::Skipped, Decision::Skip),
        (Page::Rejected, Decision::Delete),
    ] {
        let dir = Fixture::new();
        let checked = dir.0.join("checked");
        let unchecked = dir.0.join("unchecked");
        let excluded = checked.join("private");
        fs::create_dir_all(&excluded).unwrap();
        fs::create_dir(&unchecked).unwrap();
        let mut expected = Vec::new();
        for index in 0..PAGE_SIZE {
            let file = media(&dir, &format!("checked/{index:03} photo.jpg"), index + 3);
            expected.push(file.path);
        }
        media(&dir, "checked/private/omit.jpg", 2);
        let unchecked_name = if cfg!(unix) {
            "unchecked/keep\tvisible.jpg"
        } else {
            "unchecked/keep visible.jpg"
        };
        let other = media(&dir, unchecked_name, 1);
        if !other.can_resume_exact_match() {
            return;
        }
        expected.push(other.path.clone());

        let mut worker = open(&dir);
        worker
            .handle(Command::Add {
                paths: vec![checked, unchecked.clone()],
                exclude: false,
            })
            .unwrap();
        finish(&mut worker);
        worker.handle(Command::Show(Page::Review)).unwrap();
        worker.update_snapshot().unwrap();
        for _ in 0..PAGE_SIZE + 2 {
            decide(&mut worker, decision);
        }
        worker
            .handle(Command::Add {
                paths: vec![excluded],
                exclude: true,
            })
            .unwrap();
        finish(&mut worker);
        let source = worker
            .state
            .sources
            .iter()
            .find(|(source, _)| source.path == unchecked)
            .unwrap()
            .0
            .id;
        worker.handle(Command::Toggle(source, false)).unwrap();
        finish(&mut worker);

        worker.handle(Command::Show(page)).unwrap();
        worker.update_snapshot().unwrap();
        let row = worker.state.rows[0].clone();
        let select = if page == Page::Rejected {
            Command::Select(Selection::File(row.token, row.file.path), true)
        } else {
            Command::Saved(SavedAction::File(row.token, row.file.path, true))
        };
        worker.handle(select).unwrap();
        worker
            .handle(Command::SavedWindow(PAGE_SIZE..PAGE_SIZE * 2))
            .unwrap();
        worker.update_snapshot().unwrap();
        assert_eq!(worker.state.rows.len(), 1);
        assert_eq!(worker.state.rows[0].file.path, other.path);
        assert!(!worker.state.rows[0].available);
        let selection = if page == Page::Rejected {
            worker.state.selection.chosen()
        } else {
            worker.state.saved_selected
        };
        assert_eq!(selection, 1);

        let destination = dir.0.join("paths.txt");
        worker
            .handle(Command::ExportPaths(
                PathExport::Saved(decision),
                destination.clone(),
            ))
            .unwrap();
        let exported = fs::read_to_string(destination).unwrap();
        let expected = expected
            .iter()
            .map(|path| path.to_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(exported, expected.join("\n") + "\n", "{page:?}");
        assert_eq!(worker.state.offset, PAGE_SIZE);
    }
}

#[test]
fn saved_path_export_rejects_stale_pages_scanning_and_inspection() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    let reliable = Observation::read(path(&worker)).unwrap().reliable;
    decide(&mut worker, Decision::Delete);
    decide(&mut worker, Decision::Keep);
    let destination = dir.0.join("paths.txt");
    let export = |decision| Command::ExportPaths(PathExport::Saved(decision), destination.clone());
    assert!(worker.handle(export(Decision::Keep)).is_err());
    worker.handle(Command::Show(Page::Kept)).unwrap();
    assert!(worker.handle(export(Decision::Skip)).is_err());
    worker.handle(Command::Refresh).unwrap();
    assert!(worker.handle(export(Decision::Keep)).is_err());
    finish(&mut worker);
    if reliable {
        worker.handle(Command::Show(Page::Rejected)).unwrap();
        worker
            .handle(Command::Select(Selection::All, true))
            .unwrap();
        worker.handle(Command::Inspect).unwrap();
        assert!(worker.handle(export(Decision::Delete)).is_err());
        finish_inspection(&mut worker);
        assert!(worker.handle(export(Decision::Delete)).is_err());
    }
    assert!(!destination.exists());
}

#[cfg(unix)]
#[test]
fn saved_path_export_preserves_an_existing_file_if_a_path_cannot_be_written() {
    let dir = Fixture::new();
    media(&dir, "a.jpg", 1);
    media(&dir, "z\nextra line.jpg", 2);
    let mut worker = start_review(&dir);
    decide(&mut worker, Decision::Keep);
    decide(&mut worker, Decision::Keep);
    worker.handle(Command::Show(Page::Kept)).unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.rows.len(), 2);

    let destination = dir.0.join("paths.txt");
    fs::write(&destination, b"previous export\n").unwrap();
    assert!(
        worker
            .handle(Command::ExportPaths(
                PathExport::Saved(Decision::Keep),
                destination.clone()
            ))
            .is_err()
    );
    assert_eq!(fs::read(destination).unwrap(), b"previous export\n");
}

#[test]
fn saved_reset_is_durable_and_undoable() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    let kept = path(&worker).to_owned();
    decide(&mut worker, Decision::Keep);
    worker.handle(Command::Show(Page::Kept)).unwrap();
    worker.update_snapshot().unwrap();
    let saved = &worker.state.rows[0];
    assert_eq!(saved.file.path, kept);
    worker
        .handle(Command::Reset(saved.token, saved.file.path.clone()))
        .unwrap();
    worker.update_snapshot().unwrap();
    assert!(worker.state.rows.is_empty());
    assert_eq!(worker.state.remaining, 2);
    worker.handle(Command::Show(Page::Review)).unwrap();
    act(&mut worker, Action::Undo);
    assert_eq!(path(&worker), kept);
    assert_eq!(worker.state.kept, 1);
}

#[test]
fn an_interrupted_scan_does_not_forget_a_missing_entry() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    let original = path(&worker).to_owned();
    decide(&mut worker, Decision::Delete);
    fs::remove_file(original).unwrap();
    worker.refresh().unwrap();
    let source = worker.state.sources[0].0.id;
    worker
        .receive(Batch::Status(source, Status::Online))
        .unwrap();
    worker
        .receive(Batch::Problem(dir.0.clone(), "unreadable".into()))
        .unwrap();
    worker
        .receive(Batch::Status(source, Status::Unreadable))
        .unwrap();
    worker.receive(Batch::Finished).unwrap();
    worker.handle(Command::Show(Page::Rejected)).unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.rejected, 1);
    assert!(!worker.state.rows[0].available);
    assert!(worker.state.undo.is_none());
}

#[test]
fn late_batches_cannot_repopulate_a_deselected_source() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    let source = worker.state.sources[0].0.id;
    worker.refresh().unwrap();
    worker.handle(Command::Toggle(source, false)).unwrap();
    finish(&mut worker);
    assert_eq!(worker.state.found, 0);
    assert_eq!(worker.state.remaining, 0);
    assert!(worker.state.current.is_none());
}

#[test]
#[ignore = "Exercises a full evening of disk-backed reviews."]
fn review_five_hundred_files_and_reopen() {
    let dir = Fixture::new();
    for i in 0..500 {
        media(&dir, &format!("{i}.jpg"), 1);
    }
    let mut worker = start_review(&dir);
    for i in 0..500 {
        decide(
            &mut worker,
            match i % 3 {
                0 => Decision::Keep,
                1 => Decision::Delete,
                _ => Decision::Skip,
            },
        );
    }
    assert_eq!(worker.state.remaining, 0);
    drop(worker);
    let restored = open(&dir);
    if Observation::read(&dir.0.join("0.jpg")).unwrap().reliable {
        assert_eq!(
            (
                restored.state.kept,
                restored.state.rejected,
                restored.state.skipped
            ),
            (167, 167, 166)
        );
        assert!(restored.state.current.is_none());
    } else {
        assert_eq!(restored.state.remaining, 500);
    }
    for i in 0..500 {
        assert_eq!(fs::read(dir.0.join(format!("{i}.jpg"))).unwrap(), [0]);
    }
}

#[test]
fn the_first_batch_is_actionable_while_the_walker_is_blocked() {
    let dir = Fixture::new();
    let mut worker = open(&dir);
    worker
        .catalog
        .add(std::slice::from_ref(&dir.0), false)
        .unwrap();
    let file = media(&dir, "frame.jpg", 6);
    let (batches, scan) = mpsc::sync_channel(2);
    worker.scan = Some(scan);
    worker.state.page = Page::Review;
    worker.state.scanning = true;
    let (commands, requests) = mpsc::channel();
    let (updates, results) = update_channel(egui::Context::default());
    let thread = thread::spawn(move || {
        worker.run(&requests, &updates).unwrap();
    });
    let initial = results.next();
    assert_eq!(initial.replies, 1);
    assert!(initial.state.scanning);
    batches.send(Batch::Files(vec![file])).unwrap();
    let update = results.next();
    assert_eq!(update.replies, 0);
    assert!(update.state.scanning);
    let token = update.state.current.unwrap().token;
    commands
        .send(Command::Review(Action::Decide(Decision::Keep), Some(token)))
        .unwrap();
    let next = results.next();
    assert_eq!(next.replies, 1);
    assert!(next.state.scanning);
    assert_eq!(next.state.kept, 1);
    drop(commands);
    thread.join().unwrap();
}

#[test]
fn a_replaced_root_cannot_keep_a_preview_pinned() {
    let dir = Fixture::new();
    let source = dir.0.join("Camera");
    let album = source.join("album");
    fs::create_dir_all(&album).unwrap();
    fs::write(album.join("photo.jpg"), [0]).unwrap();
    let mut worker = open(&dir);
    worker
        .handle(Command::Add {
            paths: vec![source.clone()],
            exclude: false,
        })
        .unwrap();
    finish(&mut worker);
    if worker.state.sources[0].1 != Some(Status::Online) {
        return;
    }
    worker.handle(Command::Show(Page::Review)).unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(path(&worker), album.join("photo.jpg"));

    // Keep the file itself unchanged while replacing the selected root.
    let old = dir.0.join("old");
    fs::rename(&source, &old).unwrap();
    fs::create_dir(&source).unwrap();
    fs::rename(old.join("album"), &album).unwrap();
    worker.refresh().unwrap();
    finish(&mut worker);
    assert!(worker.state.current.is_none());
    assert_eq!(worker.state.remaining, 0);
}

#[test]
fn replacing_a_saved_root_requires_choosing_it_again() {
    let dir = Fixture::new();
    let source = dir.0.join("Camera");
    fs::create_dir(&source).unwrap();
    let mut worker = open(&dir);
    worker
        .handle(Command::Add {
            paths: vec![source.clone()],
            exclude: false,
        })
        .unwrap();
    finish(&mut worker);
    let reliable = worker.state.sources[0].1 == Some(Status::Online);
    fs::rename(&source, dir.0.join("old")).unwrap();
    fs::create_dir(&source).unwrap();
    fs::write(source.join("replacement.jpg"), b"new").unwrap();
    worker.refresh().unwrap();
    finish(&mut worker);
    if reliable {
        assert_eq!(worker.state.found, 0);
    }
    worker
        .handle(Command::Add {
            paths: vec![source],
            exclude: false,
        })
        .unwrap();
    finish(&mut worker);
    assert_eq!(worker.state.found, 1);
}

#[test]
fn startup_forgets_the_original_of_a_moved_album() {
    let dir = Fixture::new();
    let old_album = dir.0.join("old/album");
    fs::create_dir_all(&old_album).unwrap();
    let original = media(&dir, "old/album/photo.jpg", 4);
    if !original.reliable {
        return;
    }
    let mut worker = start_review(&dir);
    finish_hashing(&mut worker);
    assert_eq!(worker.state.hashing.completed, 1);
    decide(&mut worker, Decision::Keep);
    drop(worker);

    let new_album = dir.0.join("new/album");
    fs::create_dir_all(&new_album).unwrap();
    let relocated = new_album.join("photo.jpg");
    fs::copy(&original.path, &relocated).unwrap();
    assert_ne!(
        original.stamp.object,
        Observation::read(&relocated).unwrap().stamp.object
    );
    fs::remove_dir_all(old_album).unwrap();

    let mut resumed = open(&dir);
    resumed.handle(Command::Show(Page::Review)).unwrap();
    finish_hashing(&mut resumed);
    assert_eq!(path(&resumed), relocated);
    assert_eq!(resumed.state.copy_marker, CopyMarker::None);
    resumed.handle(Command::Show(Page::Kept)).unwrap();
    resumed.update_snapshot().unwrap();
    assert!(resumed.state.rows.is_empty());
}

#[test]
fn an_offline_source_does_not_prevent_a_healthy_source_from_forgetting_a_file() {
    let dir = Fixture::new();
    let online = dir.0.join("online");
    let offline = dir.0.join("offline");
    fs::create_dir(&online).unwrap();
    fs::create_dir(&offline).unwrap();
    let missing = media(&dir, "online/missing.jpg", 2);
    let retained = media(&dir, "offline/retained.jpg", 1);
    if !missing.reliable {
        return;
    }
    let mut worker = open(&dir);
    worker
        .handle(Command::Add {
            paths: vec![online, offline.clone()],
            exclude: false,
        })
        .unwrap();
    finish(&mut worker);
    worker.handle(Command::Show(Page::Review)).unwrap();
    worker.update_snapshot().unwrap();
    decide(&mut worker, Decision::Keep);
    decide(&mut worker, Decision::Keep);
    assert_eq!(worker.state.kept, 2);

    fs::remove_file(missing.path).unwrap();
    fs::rename(&offline, dir.0.join("disconnected")).unwrap();
    worker.handle(Command::Refresh).unwrap();
    finish(&mut worker);
    assert!(
        worker
            .state
            .sources
            .iter()
            .any(|(source, status)| { source.path == offline && *status == Some(Status::Offline) })
    );
    worker.handle(Command::Show(Page::Kept)).unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.rows.len(), 1);
    assert_eq!(worker.state.rows[0].file.path, retained.path);
    assert!(!worker.state.rows[0].available);
}

#[test]
fn an_offline_explicit_nested_source_retains_its_known_copy() {
    let dir = Fixture::new();
    let source = dir.0.join("library");
    let nested = source.join("album");
    fs::create_dir_all(&nested).unwrap();
    let online = media(&dir, "library/photo.jpg", 4);
    let retained = media(&dir, "library/album/copy.jpg", 4);
    if !online.reliable {
        return;
    }
    let mut worker = open(&dir);
    worker
        .handle(Command::Add {
            paths: vec![source, nested.clone()],
            exclude: false,
        })
        .unwrap();
    finish(&mut worker);
    worker.handle(Command::Show(Page::Review)).unwrap();
    finish_hashing(&mut worker);
    assert_eq!(worker.state.copy_marker, CopyMarker::Available(1));

    fs::rename(&nested, dir.0.join("disconnected")).unwrap();
    worker.handle(Command::Refresh).unwrap();
    finish(&mut worker);
    assert!(
        worker
            .state
            .sources
            .iter()
            .any(|(source, status)| { source.path == nested && *status == Some(Status::Offline) })
    );
    assert_eq!(path(&worker), online.path);
    let origin = worker.state.current.as_ref().unwrap().token;
    worker
        .handle(Command::Copies(origin, CopyDirection::First))
        .unwrap();
    let rows = &worker.state.copies.as_ref().unwrap().rows;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].path, retained.path);
    assert_eq!(rows[0].status, Status::Offline);
}

#[test]
fn disconnecting_after_a_scan_withdraws_the_whole_drive() {
    let dir = Fixture::new();
    let drive = dir.0.join("drive");
    fs::create_dir(&drive).unwrap();
    for file in ["one.jpg", "two.jpg", "three.jpg"] {
        fs::write(drive.join(file), [1]).unwrap();
    }
    let mut worker = open(&dir);
    worker
        .handle(Command::Add {
            paths: vec![drive.clone()],
            exclude: false,
        })
        .unwrap();
    finish(&mut worker);
    worker.handle(Command::Show(Page::Review)).unwrap();
    worker.update_snapshot().unwrap();
    decide(&mut worker, Decision::Keep);
    let token = worker.state.current.as_ref().unwrap().token;
    fs::rename(drive, dir.0.join("offline")).unwrap();
    assert!(
        worker
            .handle(Command::Review(
                Action::Decide(Decision::Delete),
                Some(token)
            ))
            .is_err()
    );
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.sources[0].1, Some(Status::Offline));
    assert_eq!(worker.state.remaining, 0);
    assert!(worker.state.undo.is_none());
    assert_eq!(worker.state.kept, 1);
    assert_eq!(worker.state.rejected, 0);
}

#[test]
fn an_offline_root_withdraws_files_already_offered_by_the_scan() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    decide(&mut worker, Decision::Keep);
    let id = worker.state.sources[0].0.id;
    worker.receive(Batch::Status(id, Status::Offline)).unwrap();
    worker.update_snapshot().unwrap();
    assert!(worker.state.current.is_none());
    assert_eq!(worker.state.remaining, 0);
    assert_eq!(worker.state.kept, 1);
    assert!(worker.state.undo.is_none());
}

#[test]
fn undo_restores_the_original_position_in_the_deferred_queue() {
    let dir = Fixture::new();
    let mut worker = review(&dir);
    let first = path(&worker).to_owned();
    decide(&mut worker, Decision::Skip);
    decide(&mut worker, Decision::Skip);
    act(&mut worker, Action::ReviewSkipped);
    assert_eq!(worker.state.remaining, 2);
    decide(&mut worker, Decision::Skip);
    assert_eq!(worker.state.remaining, 1);
    act(&mut worker, Action::Undo);
    assert_eq!(path(&worker), first);
    assert_eq!(worker.state.remaining, 2);
    let top = worker
        .catalog
        .next_candidate(Sort::Largest, worker.pass, false)
        .unwrap();
    assert_eq!(top, worker.state.current.as_ref().map(|item| item.token));
}

fn open(dir: &Fixture) -> Worker {
    let mut worker = Worker::new(Catalog::open(&dir.database()).unwrap()).unwrap();
    finish(&mut worker);
    worker
}

fn media(dir: &Fixture, name: &str, size: usize) -> Observation {
    let path = dir.0.join(name);
    fs::write(&path, vec![0; size]).unwrap();
    Observation::read(&path).unwrap()
}

fn review(dir: &Fixture) -> Worker {
    media(dir, "one.jpg", 1);
    media(dir, "two.jpg", 2);
    start_review(dir)
}

fn start_review(dir: &Fixture) -> Worker {
    let mut worker = open(dir);
    worker
        .handle(Command::Add {
            paths: vec![dir.0.clone()],
            exclude: false,
        })
        .unwrap();
    finish(&mut worker);
    worker.handle(Command::Show(Page::Review)).unwrap();
    worker.update_snapshot().unwrap();
    worker
}

fn finish(worker: &mut Worker) {
    while let Some(scan) = &worker.scan {
        let batch = scan.recv_timeout(Duration::from_secs(10)).unwrap();
        worker.receive(batch).unwrap();
    }
    worker.update_snapshot().unwrap();
}

fn path(worker: &Worker) -> &Path {
    &worker.state.current.as_ref().unwrap().path
}

fn decide(worker: &mut Worker, decision: Decision) {
    act(worker, Action::Decide(decision));
}

fn act(worker: &mut Worker, action: Action) {
    let target = if matches!(action, Action::Undo) {
        worker.state.undo
    } else {
        worker.state.current.as_ref().map(|item| item.token)
    };
    worker.handle(Command::Review(action, target)).unwrap();
    worker.update_snapshot().unwrap();
}

#[test]
fn library_progress_ignores_review_filters_and_includes_offline_and_unchecked_files() {
    let dir = Fixture::new();
    let mut worker = with_unchecked_copy(&dir);
    decide(&mut worker, Decision::Skip);
    decide(&mut worker, Decision::Keep);
    filter(
        &mut worker,
        ReviewFilters::parse(Some(MediaKind::Video), "", "", true).unwrap(),
    );
    worker.handle(Command::Show(Page::Folders)).unwrap();
    worker.update_snapshot().unwrap();
    let progress = LibraryProgress {
        total: 3,
        treated: 1,
        skipped: 1,
        total_bytes: 11,
        remaining_bytes: 8,
    };
    assert_eq!(worker.state.library_progress, Some(progress));
    fs::rename(dir.0.join("main"), dir.0.join("offline")).unwrap();
    worker.handle(Command::Refresh).unwrap();
    finish(&mut worker);
    assert_eq!(worker.state.library_progress, Some(progress));
    worker
        .handle(Command::Add {
            paths: vec![dir.0.join("other")],
            exclude: true,
        })
        .unwrap();
    finish(&mut worker);
    assert_eq!(
        worker.state.library_progress,
        Some(LibraryProgress {
            total: 2,
            total_bytes: 7,
            remaining_bytes: 4,
            ..progress
        })
    );
}

#[test]
fn folders_count_unchecked_matches_but_require_a_scan_for_recoverable_bytes() {
    let dir = Fixture::new();
    let mut worker = with_unchecked_copy(&dir);
    worker.handle(Command::Show(Page::Folders)).unwrap();
    finish_hashing(&mut worker);
    let known = DuplicateTotals {
        extra_files: 1,
        duplicated: 4,
        recoverable: 0,
    };
    assert_eq!(worker.state.duplicate_totals, Some(known));
    let unchecked = worker
        .state
        .sources
        .iter()
        .find(|(source, _)| !source.enabled)
        .unwrap()
        .0
        .id;
    worker.handle(Command::Toggle(unchecked, true)).unwrap();
    worker.update_snapshot().unwrap();
    assert!(worker.state.duplicate_totals.is_none());
    finish(&mut worker);
    assert_eq!(
        worker.state.duplicate_totals,
        Some(DuplicateTotals {
            recoverable: 4,
            ..known
        })
    );
    worker.handle(Command::Show(Page::Review)).unwrap();
    worker.update_snapshot().unwrap();
    assert!(worker.state.duplicate_totals.is_none());
}

#[test]
fn unchecked_copies_are_hashed_without_discovering_more_files() {
    let dir = Fixture::new();
    let mut worker = with_unchecked_copy(&dir);
    fs::write(dir.0.join("other/unseen.jpg"), [0; 4]).unwrap();
    let origin = worker.state.current.as_ref().unwrap().token;
    finish_hashing(&mut worker);
    assert_eq!(worker.state.hashing.total, 3);
    assert_eq!(worker.state.hashing.completed, 3);
    assert_eq!(worker.state.copy_marker, CopyMarker::Available(1));
    assert_eq!(worker.state.remaining, 2);
    assert_eq!(worker.state.current.as_ref().unwrap().token, origin);
    worker
        .handle(Command::Copies(origin, CopyDirection::First))
        .unwrap();
    let page = worker.state.copies.as_ref().unwrap();
    assert_eq!(page.rows.len(), 1);
    let row = page.rows[0].clone();
    assert_eq!(row.path, dir.0.join("other/copy.jpg"));
    assert_eq!(
        worker
            .reveal_copy(origin, row.token, &row.path)
            .unwrap()
            .path,
        row.path
    );
    assert!(worker.catalog.current(row.token.id).unwrap().is_none());
    assert!(worker.state.undo.is_none());
}

#[test]
fn changing_filters_ends_copy_detours_and_replaces_their_history_edges() {
    let dir = Fixture::new();
    let mut worker = with_unchecked_copy(&dir);
    finish_hashing(&mut worker);
    let images = ReviewFilters::parse(Some(MediaKind::Image), "", "", false).unwrap();
    filter(&mut worker, images);
    let origin = worker.state.current.as_ref().unwrap().token;
    worker.handle(Command::ReviewCopies(origin)).unwrap();
    act(&mut worker, Action::Next);
    assert!(path(&worker).ends_with("other/copy.jpg"));
    act(&mut worker, Action::Next);
    act(&mut worker, Action::Previous);
    assert!(path(&worker).ends_with("other/copy.jpg"));
    worker
        .handle(Command::ReviewCopies(
            worker.state.current.as_ref().unwrap().token,
        ))
        .unwrap();
    filter(&mut worker, ReviewFilters::default());
    assert_eq!(worker.state.copy_marker, CopyMarker::Available(1));
    assert!(path(&worker).ends_with("main/origin.jpg"));
    act(&mut worker, Action::Next);
    assert!(path(&worker).ends_with("main/next.jpg"));
    act(&mut worker, Action::Previous);
    assert!(path(&worker).ends_with("main/origin.jpg"));
}

#[test]
fn duplicate_filter_withdraws_the_preview_when_the_last_copy_changes() {
    let dir = Fixture::new();
    let mut worker = with_unchecked_copy(&dir);
    let duplicates = ReviewFilters::parse(None, "", "", true).unwrap();
    filter(&mut worker, duplicates);
    assert_eq!(worker.state.summary(), "Looking for duplicates…");
    finish_hashing(&mut worker);
    assert_eq!(worker.state.remaining, 1);
    let origin = worker.state.current.as_ref().unwrap().token;
    fs::write(dir.0.join("other/copy.jpg"), b"changed").unwrap();
    worker
        .handle(Command::Copies(origin, CopyDirection::First))
        .unwrap();
    worker.update_snapshot().unwrap();
    assert!(worker.state.current.is_none());
    assert_eq!(worker.state.remaining, 0);
    assert!(worker.state.copies.is_none());
    assert!(worker.state.summary().contains("incomplete"));
}

#[test]
fn a_previous_copy_visit_cannot_bypass_the_filter_on_a_normal_return() {
    let dir = Fixture::new();
    media(&dir, "a.jpg", 4);
    media(&dir, "b.jpg", 4);
    let mut worker = start_review(&dir);
    finish_hashing(&mut worker);
    filter(
        &mut worker,
        ReviewFilters::parse(None, "", "", true).unwrap(),
    );
    let origin = worker.state.current.clone().unwrap();
    worker.handle(Command::ReviewCopies(origin.token)).unwrap();
    act(&mut worker, Action::Next);
    let copy = worker.state.current.as_ref().unwrap().token;
    worker.handle(Command::EndCopies).unwrap();
    act(&mut worker, Action::Previous);
    decide(&mut worker, Decision::Keep);
    assert_eq!(worker.state.current.as_ref().unwrap().token, copy);
    fs::write(origin.path, b"changed").unwrap();
    worker.show_copies(copy, CopyDirection::First).unwrap();
    worker.update_snapshot().unwrap();
    assert!(worker.state.current.is_none());
}

#[test]
fn a_copy_detour_preserves_the_queue_and_allows_undo_and_correction() {
    let dir = Fixture::new();
    let mut worker = with_unchecked_copy(&dir);
    finish_hashing(&mut worker);
    let origin = worker.state.current.clone().unwrap();
    worker.handle(Command::ReviewCopies(origin.token)).unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.copy_marker, CopyMarker::Reviewing(1));
    assert_eq!(path(&worker), origin.path);
    decide(&mut worker, Decision::Keep);
    let copy = dir.0.join("other/copy.jpg");
    assert_eq!(path(&worker), copy);
    assert_eq!(worker.state.remaining, 1);
    decide(&mut worker, Decision::Delete);
    assert!(!matches!(
        worker.state.copy_marker,
        CopyMarker::Reviewing(_)
    ));
    assert_eq!(path(&worker), dir.0.join("main/next.jpg"));
    assert_eq!(worker.state.rejected, 1);
    assert_eq!(worker.state.kept, 1);
    act(&mut worker, Action::Previous);
    assert_eq!(path(&worker), copy);
    act(&mut worker, Action::Next);
    act(&mut worker, Action::Undo);
    assert_eq!(path(&worker), copy);
    assert_eq!(worker.state.rejected, 0);
    act(&mut worker, Action::Previous);
    assert_eq!(path(&worker), origin.path);
    act(&mut worker, Action::Next);
    assert_eq!(path(&worker), copy);
    decide(&mut worker, Decision::Keep);
    assert_eq!(worker.state.kept, 2);
    assert_eq!(path(&worker), dir.0.join("main/next.jpg"));
    let rules = worker.catalog.sources().unwrap();
    assert!(
        !rules
            .iter()
            .find(|source| source.path.ends_with("other"))
            .unwrap()
            .enabled
    );
    assert_eq!(fs::read(copy).unwrap(), [0; 4]);
}

#[test]
fn a_copy_detour_after_browsing_returns_to_the_ordinary_successor() {
    let dir = Fixture::new();
    drop(with_unchecked_copy(&dir));
    let bypassed = media(&dir, "main/bypassed.jpg", 5);
    let mut worker = open(&dir);
    finish_hashing(&mut worker);
    assert_eq!(path(&worker), bypassed.path);
    act(&mut worker, Action::Next);
    assert!(path(&worker).ends_with("main/origin.jpg"));
    let origin = worker.state.current.as_ref().unwrap().token;

    worker.handle(Command::ReviewCopies(origin)).unwrap();
    decide(&mut worker, Decision::Keep);
    assert!(path(&worker).ends_with("other/copy.jpg"));
    decide(&mut worker, Decision::Delete);
    assert!(path(&worker).ends_with("main/next.jpg"));
}

#[test]
fn forward_navigation_through_copies_does_not_decide_or_reorder_files() {
    let dir = Fixture::new();
    let mut worker = with_unchecked_copy(&dir);
    finish_hashing(&mut worker);
    let origin = worker.state.current.clone().unwrap();
    worker.handle(Command::ReviewCopies(origin.token)).unwrap();
    act(&mut worker, Action::Next);
    assert!(path(&worker).ends_with("copy.jpg"));
    act(&mut worker, Action::Next);
    assert!(path(&worker).ends_with("next.jpg"));
    assert_eq!(worker.state.remaining, 2);
    assert!(worker.state.undo.is_none());
    decide(&mut worker, Decision::Keep);
    assert_eq!(path(&worker), origin.path);
}

#[test]
fn ending_copy_review_before_a_decision_preserves_normal_order() {
    let dir = Fixture::new();
    let mut worker = with_unchecked_copy(&dir);
    finish_hashing(&mut worker);
    let origin = worker.state.current.as_ref().unwrap().token;
    worker.handle(Command::ReviewCopies(origin)).unwrap();
    worker.handle(Command::EndCopies).unwrap();
    decide(&mut worker, Decision::Keep);
    assert!(path(&worker).ends_with("next.jpg"));
    assert!(worker.handle(Command::ReviewCopies(origin)).is_err());
}

#[test]
fn a_skipped_copy_is_not_repeated_in_the_same_pass() {
    let dir = Fixture::new();
    media(&dir, "first.jpg", 4);
    media(&dir, "second.jpg", 4);
    let mut worker = start_review(&dir);
    finish_hashing(&mut worker);
    let first = path(&worker).to_owned();
    decide(&mut worker, Decision::Skip);
    let second = worker.state.current.as_ref().unwrap().token;
    worker.handle(Command::ReviewCopies(second)).unwrap();
    decide(&mut worker, Decision::Keep);
    assert_eq!(path(&worker), first);
    decide(&mut worker, Decision::Skip);
    assert!(worker.state.current.is_none());
    assert_eq!(worker.state.skipped, 1);
    act(&mut worker, Action::ReviewSkipped);
    assert_eq!(path(&worker), first);
}

#[test]
fn an_indexed_apple_double_file_leaves_review_and_stays_hidden_offline() {
    let dir = Fixture::new();
    let folder = dir.0.join("drive");
    fs::create_dir(&folder).unwrap();
    let path = folder.join("._photo.jpg");
    let mut header = [0; 38];
    header[..8].copy_from_slice(&[0, 5, 22, 7, 0, 2, 0, 0]);
    header[25] = 1;
    header[29] = 9;
    header[33] = 38;
    fs::write(&path, header).unwrap();
    let mut worker = open(&dir);
    worker
        .catalog
        .add(std::slice::from_ref(&folder), false)
        .unwrap();
    worker
        .catalog
        .merge(&[Observation::read(&path).unwrap()])
        .unwrap();
    worker.handle(Command::Show(Page::Review)).unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.remaining, 1);
    worker.handle(Command::Refresh).unwrap();
    finish(&mut worker);
    assert_eq!(worker.state.found, 0);
    assert_eq!(worker.state.remaining, 0);
    assert!(worker.state.current.is_none());
    drop(worker);

    let away = dir.0.join("away");
    fs::rename(&folder, &away).unwrap();
    let mut worker = open(&dir);
    assert_eq!(worker.catalog.library_progress().unwrap().total, 0);
    assert_eq!(worker.catalog.hash_totals().unwrap().files, (0, 0));
    fs::rename(&away, &folder).unwrap();
    fs::write(&path, [42; 50]).unwrap();
    worker.handle(Command::Refresh).unwrap();
    finish(&mut worker);
    assert_eq!(worker.state.found, 1);
    assert_eq!(worker.state.remaining, 1);
}

#[test]
fn removing_includes_hides_saved_files_until_the_parent_is_added() {
    let dir = Fixture::new();
    let mut worker = with_unchecked_copy(&dir);
    finish_hashing(&mut worker);
    let reliable = Observation::read(path(&worker)).unwrap().reliable;
    assert_eq!(worker.state.copy_marker, CopyMarker::Available(1));
    let sources = worker.catalog.sources().unwrap();
    let unchecked = sources.iter().find(|source| !source.enabled).unwrap();
    worker.handle(Command::Remove(unchecked.id)).unwrap();
    finish(&mut worker);
    assert_eq!(worker.state.copy_marker, CopyMarker::None);
    assert_eq!(worker.catalog.hash_totals().unwrap().files, (2, 2));
    decide(&mut worker, Decision::Keep);
    decide(&mut worker, Decision::Skip);
    let main = sources.iter().find(|source| source.enabled).unwrap();
    worker.handle(Command::Remove(main.id)).unwrap();
    finish(&mut worker);
    assert_eq!(worker.state.remaining, 0);
    drop(worker);

    let mut worker = open(&dir);
    assert_eq!(worker.catalog.library_progress().unwrap().total, 0);
    assert_eq!(worker.catalog.hash_totals().unwrap().files, (0, 0));
    assert_eq!(worker.catalog.saved_skips().unwrap(), 0);
    assert_eq!(worker.state.kept, 0);
    worker
        .handle(Command::Add {
            paths: vec![dir.0.clone()],
            exclude: false,
        })
        .unwrap();
    finish(&mut worker);
    if reliable {
        assert_eq!(worker.catalog.hash_totals().unwrap().files, (3, 3));
        assert_eq!(worker.state.kept, 1);
        assert_eq!(worker.catalog.saved_skips().unwrap(), 1);
    }
}

#[test]
fn removing_a_parent_preserves_only_the_remaining_included_subtree() {
    let dir = Fixture::new();
    for name in ["trip", "trip 2"] {
        fs::create_dir(dir.0.join(name)).unwrap();
        media(&dir, &format!("{name}/photo.jpg"), 1);
    }
    let mut worker = start_review(&dir);
    let parent = worker.state.sources[0].0.id;
    worker
        .handle(Command::Add {
            paths: vec![dir.0.join("trip")],
            exclude: false,
        })
        .unwrap();
    finish(&mut worker);
    worker.handle(Command::Remove(parent)).unwrap();
    finish(&mut worker);
    assert_eq!(worker.catalog.library_progress().unwrap().total, 1);
    assert_eq!(path(&worker), dir.0.join("trip/photo.jpg"));
}

#[test]
fn refreshing_with_an_exclusion_cancels_the_detour_and_keeps_saved_evidence() {
    let dir = Fixture::new();
    let mut worker = with_unchecked_copy(&dir);
    finish_hashing(&mut worker);
    let origin = worker.state.current.as_ref().unwrap().token;
    worker.handle(Command::ReviewCopies(origin)).unwrap();
    worker
        .handle(Command::Add {
            paths: vec![dir.0.join("other")],
            exclude: true,
        })
        .unwrap();
    finish(&mut worker);
    finish_hashing(&mut worker);
    assert!(!matches!(
        worker.state.copy_marker,
        CopyMarker::Reviewing(_)
    ));
    assert_eq!(worker.state.copy_marker, CopyMarker::None);
    assert_eq!(worker.state.hashing.total, 2);
    assert_eq!(worker.state.hashing.total_bytes, 7);
    let origin = worker.state.current.as_ref().unwrap().token;
    assert!(
        worker
            .handle(Command::Copies(origin, CopyDirection::First))
            .is_err()
    );
    let duplicates = ReviewFilters::parse(None, "", "", true).unwrap();
    filter(&mut worker, duplicates);
    assert_eq!(worker.state.remaining, 0);
    assert!(worker.state.current.is_none());

    let exclusion = worker
        .state
        .sources
        .iter()
        .find(|(source, _)| source.exclude)
        .unwrap()
        .0
        .id;
    worker.handle(Command::Toggle(exclusion, false)).unwrap();
    finish(&mut worker);
    // The disabled include is still known and needs no new read.
    assert_eq!(worker.state.hashing.total_bytes, 11);
    assert_eq!(worker.state.hashing.completed_bytes, 11);
    assert_eq!(worker.state.hashing.completed, 3);
    assert_eq!(worker.state.copy_marker, CopyMarker::Available(1));
    assert_eq!(worker.state.remaining, 1);
    assert_eq!(worker.state.current.as_ref().unwrap().token, origin);
}

#[test]
fn offline_evidence_does_not_grant_review_access() {
    let dir = Fixture::new();
    let mut worker = with_unchecked_copy(&dir);
    finish_hashing(&mut worker);
    fs::rename(dir.0.join("other"), dir.0.join("offline")).unwrap();
    let origin = worker.state.current.as_ref().unwrap().token;
    worker
        .handle(Command::Copies(origin, CopyDirection::First))
        .unwrap();
    let row = worker.state.copies.as_ref().unwrap().rows[0].clone();
    assert_eq!(row.status, Status::Offline);
    assert!(worker.reveal_copy(origin, row.token, &row.path).is_err());
    worker.handle(Command::ReviewCopies(origin)).unwrap();
    decide(&mut worker, Decision::Keep);
    assert!(path(&worker).ends_with("next.jpg"));
    assert_eq!(worker.catalog.hash_totals().unwrap().files, (3, 3));
}

#[test]
fn replacement_after_opening_the_popup_cannot_be_revealed() {
    let dir = Fixture::new();
    let mut worker = with_unchecked_copy(&dir);
    finish_hashing(&mut worker);
    let origin = worker.state.current.as_ref().unwrap().token;
    worker
        .handle(Command::Copies(origin, CopyDirection::First))
        .unwrap();
    let row = worker.state.copies.as_ref().unwrap().rows[0].clone();
    fs::write(&row.path, b"replaced").unwrap();
    assert!(worker.reveal_copy(origin, row.token, &row.path).is_err());
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.copy_marker, CopyMarker::None);
    assert_eq!(worker.state.hashing.completed, 2);
    assert_eq!(worker.state.hashing.completed_bytes, 7);
}

#[test]
fn changing_hash_speed_keeps_the_current_read_and_survives_reopening() {
    let dir = Fixture::new();
    let size = 16 * 1024 * 1024;
    fs::File::create(dir.0.join("video.mp4"))
        .unwrap()
        .set_len(size)
        .unwrap();
    let mut worker = start_review(&dir);
    assert_eq!(worker.state.hashing.speed, HashSpeed::Background);
    worker.handle(Command::Show(Page::Folders)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while worker
        .state
        .hashing
        .file_bytes
        .is_none_or(|(read, _)| read == 0)
    {
        assert!(worker.state.hashing.active && Instant::now() < deadline);
        worker.hash_step().unwrap();
    }
    let progress = worker.state.hashing.file_bytes;
    assert_eq!(progress.unwrap().1, size);
    assert_eq!(worker.state.hashing.total_bytes, size);
    assert_eq!(worker.state.hashing.completed_bytes, 0);
    worker.state.hashing.bytes_per_second = Some(15_000_000);
    worker.state.hashing.eta = Some(Duration::from_secs(2));
    worker
        .handle(Command::HashSpeed(HashSpeed::Maximum))
        .unwrap();
    assert_eq!(worker.state.hashing.bytes_per_second, None);
    assert_eq!(worker.state.hashing.eta, None);
    assert_eq!(worker.state.hashing.file_bytes, progress);
    assert_eq!(worker.state.hashing.completed, 0);
    finish_hashing(&mut worker);
    assert_eq!(worker.state.hashing.completed, 1);
    assert!(worker.state.hashing.file_bytes.is_none());
    assert_eq!(worker.state.hashing.completed_bytes, size);
    drop(worker);
    let mut worker = open(&dir);
    assert_eq!(worker.state.hashing.speed, HashSpeed::Maximum);
    worker
        .handle(Command::HashSpeed(HashSpeed::Background))
        .unwrap();
    drop(worker);
    assert_eq!(open(&dir).state.hashing.speed, HashSpeed::Background);
}

#[test]
fn a_pause_while_playback_has_priority_survives_restart() {
    let dir = Fixture::new();
    let mut worker = with_unchecked_copy(&dir);
    worker.hashing.playback_busy.store(true, Ordering::Relaxed);
    worker.hash_step().unwrap();
    worker.state.hashing.bytes_per_second = Some(1_000_000);
    worker.state.hashing.eta = Some(Duration::from_secs(4));
    worker.handle(Command::HashPause(true)).unwrap();
    assert_eq!(worker.state.hashing.bytes_per_second, None);
    assert_eq!(worker.state.hashing.eta, None);
    assert_eq!(worker.catalog.hash_totals().unwrap().files, (0, 3));
    drop(worker);
    let mut worker = open(&dir);
    assert!(worker.state.hashing.paused && !worker.state.hashing.active);
    worker.handle(Command::HashPause(false)).unwrap();
    finish_hashing(&mut worker);
    assert_eq!(worker.state.hashing.completed, 3);
}

#[test]
fn a_cancelled_read_cannot_publish_after_an_exclusion() {
    let dir = Fixture::new();
    let mut worker = with_unchecked_copy(&dir);
    worker.hashing.playback_busy.store(true, Ordering::Relaxed);
    worker.hash_step().unwrap();
    worker
        .handle(Command::Add {
            paths: vec![dir.0.join("main")],
            exclude: true,
        })
        .unwrap();
    finish(&mut worker);
    worker.hashing.playback_busy.store(false, Ordering::Relaxed);
    finish_hashing(&mut worker);
    assert_eq!(worker.state.hashing.completed, 1);
    assert_eq!(worker.state.hashing.total, 1);
    assert_eq!(worker.state.hashing.waiting, 0);
    assert!(worker.state.current.is_none());
}

#[test]
fn scanning_and_hashing_finish_without_ui_polling() {
    let dir = Fixture::new();
    let files = 12;
    for index in 1..=files {
        media(&dir, &format!("{index}.jpg"), index);
    }
    let mut worker = open(&dir);
    worker
        .handle(Command::Add {
            paths: vec![dir.0.clone()],
            exclude: false,
        })
        .unwrap();
    let db = rusqlite::Connection::open_with_flags(
        dir.database(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let (mut library, requests, updates) = library_channels(Snapshot::default(), 1);
    let thread = thread::spawn(move || {
        worker.run(&requests, &updates).unwrap();
    });

    // Wait for the idle snapshot without taking it. Verify the
    // committed hashes independently before the first UI poll.
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if library
            .updates
            .latest
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|update| !update.state.scanning && !update.state.hashing.active)
        {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let completed: usize = db
        .query_row(
            "SELECT count(*) FROM files WHERE digest IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    library.poll();
    let progress = library.state.hashing.clone();
    let busy = library.busy();
    drop(library);
    thread.join().unwrap();
    assert_eq!(completed, files);
    assert_eq!(progress.completed, files);
    assert!(!progress.active && !busy);
}

#[test]
fn hash_updates_cannot_acknowledge_commands_or_restart_the_preview() {
    let dir = Fixture::new();
    let worker = with_unchecked_copy(&dir);
    let (initial, updates) = hash_updates(worker);
    for state in &updates {
        assert_eq!(initial.preview(), state.preview());
    }
    assert_eq!(
        updates.last().unwrap().copy_marker,
        CopyMarker::Available(1)
    );
}

#[test]
fn duplicate_filter_wakes_up_when_an_unchecked_peer_finishes_hashing() {
    let dir = Fixture::new();
    let mut worker = with_unchecked_copy(&dir);
    finish_hashing(&mut worker);
    let origin = worker.state.current.as_ref().unwrap().token;
    worker.show_copies(origin, CopyDirection::First).unwrap();
    let peer = worker.state.copies.as_ref().unwrap().rows[0].clone();
    worker.catalog.admit_copy(peer.token).unwrap();
    worker.catalog.decide(peer.token, Decision::Keep).unwrap();
    worker.catalog.invalidate_fingerprint(peer.token).unwrap();
    worker.refresh().unwrap();
    finish(&mut worker);
    filter(
        &mut worker,
        ReviewFilters::parse(None, "", "", true).unwrap(),
    );

    // Only the unchecked peer still needs a digest. Change its mark
    // while the read is in flight so the job token is stale.
    let saved = worker
        .catalog
        .saved(Decision::Keep, 0, 1)
        .unwrap()
        .remove(0);
    assert!(!saved.available);
    assert!(!worker.hash_step().unwrap());
    worker.catalog.reset(saved.token, &saved.file.path).unwrap();
    let (initial, updates) = hash_updates(worker);
    assert!(initial.preview().is_none());
    let last = updates.last().unwrap();
    assert_eq!(last.remaining, 1);
    assert_eq!(last.current.as_ref().unwrap().token, origin);
    assert_eq!(last.copy_marker, CopyMarker::Available(1));
}

fn hash_updates(mut worker: Worker) -> (Snapshot, Vec<Snapshot>) {
    let initial = worker.state.clone();
    let (commands, requests) = mpsc::channel();
    let (updates, results) = update_channel(egui::Context::default());
    let thread = thread::spawn(move || {
        worker.run(&requests, &updates).unwrap();
    });
    let mut snapshots = Vec::new();
    loop {
        let update = results.next();
        assert_eq!(update.replies, usize::from(snapshots.is_empty()));
        let active = update.state.hashing.active;
        snapshots.push(update.state);
        if !active {
            break;
        }
    }
    drop(commands);
    thread.join().unwrap();
    (initial, snapshots)
}

fn with_unchecked_copy(dir: &Fixture) -> Worker {
    let main = dir.0.join("main");
    let other = dir.0.join("other");
    fs::create_dir(&main).unwrap();
    fs::create_dir(&other).unwrap();
    fs::write(main.join("origin.jpg"), [0; 4]).unwrap();
    fs::write(main.join("next.jpg"), [0; 3]).unwrap();
    fs::write(other.join("copy.jpg"), [0; 4]).unwrap();
    let mut worker = open(dir);
    worker
        .handle(Command::Add {
            paths: vec![main, other.clone()],
            exclude: false,
        })
        .unwrap();
    finish(&mut worker);
    let id = worker
        .catalog
        .sources()
        .unwrap()
        .into_iter()
        .find(|source| source.path == other)
        .unwrap()
        .id;
    worker.handle(Command::Toggle(id, false)).unwrap();
    finish(&mut worker);
    worker.handle(Command::Show(Page::Review)).unwrap();
    worker.update_snapshot().unwrap();
    worker
}

fn finish_hashing(worker: &mut Worker) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while worker.state.hashing.active {
        assert!(
            Instant::now() < deadline,
            "Background hashing failed to settle"
        );
        worker.hash_step().unwrap();
    }
    worker.update_snapshot().unwrap();
}

#[test]
fn delete_others_rejects_pending_matches_across_pages_and_keeps_prior_decisions() {
    let dir = Fixture::new();
    for index in 0..PAGE_SIZE + 5 {
        media(&dir, &format!("{index}.jpg"), 8);
    }
    let next = media(&dir, "next.jpg", 3);
    if !next.can_resume_exact_match() {
        return;
    }
    let mut worker = start_review(&dir);
    finish_hashing(&mut worker);
    let kept = path(&worker).to_owned();
    decide(&mut worker, Decision::Keep);
    decide(&mut worker, Decision::Delete);
    decide(&mut worker, Decision::Skip);
    let origin = worker.state.current.clone().unwrap();
    let selected = prepare_copies(&mut worker, CopyAction::KeepCurrent);
    assert_eq!(selected.peers.len(), PAGE_SIZE + 2);
    assert_eq!(worker.state.rejected, 1);
    assert_eq!(worker.state.kept, 1);
    worker
        .handle(Command::ConfirmCopies(origin.token, selected))
        .unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.skipped, 0);
    assert_eq!(worker.state.kept, 2);
    assert_eq!(worker.state.rejected, PAGE_SIZE + 3);
    assert_eq!(path(&worker), next.path);
    let survivors = worker.catalog.saved(Decision::Keep, 0, 3).unwrap();
    for name in [&kept, &origin.path] {
        assert!(survivors.iter().any(|row| row.file.path == *name));
    }
    for index in 0..PAGE_SIZE + 5 {
        assert_eq!(
            fs::read(dir.0.join(format!("{index}.jpg"))).unwrap(),
            [0; 8]
        );
    }
    act(&mut worker, Action::Undo);
    assert_eq!(worker.state.rejected, PAGE_SIZE + 2);
}

#[test]
fn delete_others_ignores_unchecked_offline_and_hard_linked_matches() {
    let dir = Fixture::new();
    let mut worker = with_unchecked_copy(&dir);
    worker.handle(Command::Sort(Sort::Path)).unwrap();
    let peer = media(&dir, "main/peer.jpg", 4);
    if !peer.reliable {
        return;
    }
    let linked = media(&dir, "main/linked.jpg", 4);
    fs::hard_link(&linked.path, dir.0.join("main/another.jpg")).unwrap();
    let offline = media(&dir, "main/offline.jpg", 4);
    worker.handle(Command::Refresh).unwrap();
    finish(&mut worker);
    finish_hashing(&mut worker);
    fs::rename(&offline.path, dir.0.join("gone")).unwrap();
    let origin = worker.state.current.as_ref().unwrap().token;
    let selected = prepare_copies(&mut worker, CopyAction::KeepCurrent);
    assert_eq!(selected.peers.len(), 1);
    worker
        .handle(Command::ConfirmCopies(origin, selected))
        .unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.rejected, 1);
    assert_eq!(
        worker.catalog.saved(Decision::Delete, 0, 1).unwrap()[0]
            .file
            .path,
        peer.path
    );
}

#[test]
fn delete_all_marks_the_current_file_and_skipped_peers_but_preserves_protected_copies() {
    let dir = Fixture::new();
    let mut worker = with_unchecked_copy(&dir);
    let kept = media(&dir, "main/a-kept.jpg", 4);
    let skipped = media(&dir, "main/b-skipped.jpg", 4);
    let current = media(&dir, "main/c-current.jpg", 4);
    if !current.can_resume_exact_match() {
        return;
    }
    worker.handle(Command::Sort(Sort::Path)).unwrap();
    worker.handle(Command::Refresh).unwrap();
    finish(&mut worker);
    finish_hashing(&mut worker);
    act(&mut worker, Action::First);
    assert_eq!(path(&worker), kept.path);
    decide(&mut worker, Decision::Keep);
    assert_eq!(path(&worker), skipped.path);
    decide(&mut worker, Decision::Skip);
    assert_eq!(path(&worker), current.path);

    let origin = worker.state.current.as_ref().unwrap().token;
    let prepared = prepare_copies(&mut worker, CopyAction::DeleteAll);
    assert_eq!(prepared.action, CopyAction::DeleteAll);
    assert_eq!(prepared.peers.len(), 2);
    assert!(
        prepared
            .peers
            .iter()
            .any(|token| token.decision() == Some(Decision::Skip))
    );
    assert_eq!(prepared.unchanged, 2);
    worker
        .handle(Command::ConfirmCopies(origin, prepared))
        .unwrap();
    worker.update_snapshot().unwrap();
    assert_eq!(worker.state.kept, 1);
    assert_eq!(worker.state.skipped, 0);
    assert_eq!(worker.state.rejected, 3);
    assert_eq!(path(&worker), dir.0.join("main/next.jpg"));
    let rejected = worker.catalog.saved(Decision::Delete, 0, 3).unwrap();
    assert!(rejected.iter().any(|row| row.file.path == current.path));
    assert!(rejected.iter().any(|row| row.file.path == skipped.path));
    for row in rejected {
        assert_eq!(fs::read(row.file.path).unwrap(), [0; 4]);
    }
    act(&mut worker, Action::Undo);
    assert_eq!(worker.state.rejected, 2);
}

#[test]
fn delete_all_can_mark_the_current_file_when_every_peer_is_protected() {
    let dir = Fixture::new();
    let mut worker = with_unchecked_copy(&dir);
    if !Observation::read(path(&worker))
        .unwrap()
        .can_resume_exact_match()
    {
        return;
    }
    finish_hashing(&mut worker);
    let origin = worker.state.current.as_ref().unwrap().token;
    let prepared = prepare_copies(&mut worker, CopyAction::DeleteAll);
    assert_eq!(prepared.peers, []);
    assert_eq!(prepared.unchanged, 1);
    worker
        .handle(Command::ConfirmCopies(origin, prepared))
        .unwrap();
    worker.update_snapshot().unwrap();
    let rejected = worker.catalog.saved(Decision::Delete, 0, 2).unwrap();
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0].token.id, origin.id);
}

#[test]
fn delete_all_refuses_a_hard_link_as_the_current_file() {
    let dir = Fixture::new();
    let linked = media(&dir, "a-linked.jpg", 4);
    if !linked.reliable {
        return;
    }
    fs::hard_link(&linked.path, dir.0.join("b-link.jpg")).unwrap();
    media(&dir, "c-independent.jpg", 4);
    let mut worker = start_review(&dir);
    worker.handle(Command::Sort(Sort::Path)).unwrap();
    act(&mut worker, Action::First);
    finish_hashing(&mut worker);
    assert_eq!(path(&worker), linked.path);
    let origin = worker.state.current.as_ref().unwrap().token;
    worker
        .handle(Command::Copies(origin, CopyDirection::First))
        .unwrap();
    assert!(
        worker
            .handle(Command::PrepareCopies(origin, CopyAction::DeleteAll))
            .is_err()
    );
    assert!(worker.state.copies.as_ref().unwrap().prepared.is_none());
    assert_eq!(worker.state.rejected, 0);
}

#[test]
fn copy_actions_require_the_same_confirmation_and_all_files_to_still_match() {
    for (action, change_current) in [
        (CopyAction::KeepCurrent, false),
        (CopyAction::KeepCurrent, true),
        (CopyAction::DeleteAll, false),
        (CopyAction::DeleteAll, true),
    ] {
        let dir = Fixture::new();
        if !media(&dir, "a.jpg", 4).can_resume_exact_match() {
            return;
        }
        media(&dir, "b.jpg", 4);
        media(&dir, "c.jpg", 4);
        let mut worker = start_review(&dir);
        finish_hashing(&mut worker);
        let origin = worker.state.current.clone().unwrap();
        let stale = prepare_copies(&mut worker, action);
        let selected = prepare_copies(&mut worker, action);
        assert!(
            worker
                .handle(Command::ConfirmCopies(origin.token, stale))
                .is_err()
        );
        let changed = if change_current {
            origin.path
        } else {
            worker
                .catalog
                .lookup(selected.peers[1])
                .unwrap()
                .unwrap()
                .path
        };
        fs::write(changed, b"replacement").unwrap();
        assert!(
            worker
                .handle(Command::ConfirmCopies(origin.token, selected))
                .is_err()
        );
        let counts = worker.catalog.counts().unwrap();
        assert_eq!((counts.kept, counts.rejected), (0, 0));
        assert!(worker.catalog.undo_target().unwrap().is_none());
    }
}

fn prepare_copies(worker: &mut Worker, action: CopyAction) -> Arc<PreparedCopies> {
    let origin = worker.state.current.as_ref().unwrap().token;
    worker
        .handle(Command::Copies(origin, CopyDirection::First))
        .unwrap();
    worker
        .handle(Command::PrepareCopies(origin, action))
        .unwrap();
    worker.update_snapshot().unwrap();
    worker
        .state
        .copies
        .as_ref()
        .unwrap()
        .prepared
        .clone()
        .unwrap()
}

#[test]
fn copy_pages_have_no_gaps_and_only_visible_rows_can_be_revealed() {
    let dir = Fixture::new();
    for index in 0..PAGE_SIZE + 2 {
        media(&dir, &format!("{index}.jpg"), 8);
    }
    let mut worker = start_review(&dir);
    let mut reader = crate::fingerprint::Reader::new();
    for id in worker.catalog.pending(0).unwrap() {
        let item = worker.catalog.pending_file(id).unwrap().unwrap();
        let fingerprint = reader
            .read(&item.file, crate::fingerprint::Mode::Full, |_| Ok(()))
            .unwrap();
        worker
            .catalog
            .record_fingerprint(&item, &fingerprint)
            .unwrap();
    }
    worker.update_snapshot().unwrap();
    assert_eq!(
        worker.state.copy_marker,
        CopyMarker::Available(PAGE_SIZE + 1)
    );
    let origin = worker.state.current.as_ref().unwrap().token;
    worker.show_copies(origin, CopyDirection::First).unwrap();
    let first = worker.state.copies.clone().unwrap();
    assert!(first.next && !first.previous);
    assert_eq!(first.rows.len(), PAGE_SIZE);
    assert_eq!(first.totals.extra_files, PAGE_SIZE + 1);
    assert_eq!(first.totals.duplicated, (PAGE_SIZE as u64 + 1) * 8);
    worker.show_copies(origin, CopyDirection::Next).unwrap();
    let last = worker.state.copies.as_ref().unwrap();
    assert!(last.previous && !last.next);
    assert_eq!(last.rows.len(), 1);
    assert_eq!(last.totals, first.totals);
    assert!(
        first
            .rows
            .iter()
            .all(|row| row.token.id < last.rows[0].token.id)
    );
    let row = &first.rows[0];
    assert!(worker.reveal_copy(origin, row.token, &row.path).is_err());
    worker.show_copies(origin, CopyDirection::Previous).unwrap();
    let previous = worker.state.copies.as_ref().unwrap();
    assert!(
        previous
            .rows
            .iter()
            .map(|row| row.token)
            .eq(first.rows.iter().map(|row| row.token))
    );
}

#[test]
fn a_missing_subdirectory_does_not_block_hashing_its_siblings() {
    let dir = Fixture::new();
    let folder = dir.0.join("album");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("missing.jpg"), [0; 8]).unwrap();
    media(&dir, "surviving.jpg", 8);
    let mut worker = start_review(&dir);
    fs::rename(&folder, dir.0.join("renamed")).unwrap();
    finish_hashing(&mut worker);
    assert_eq!(worker.state.hashing.waiting, 1);
    assert_eq!(worker.state.hashing.completed, 1);
}

#[test]
fn sampling_prioritizes_likely_duplicates_then_finishes_unmatched_files() {
    let dir = Fixture::new();
    for name in ["a.jpg", "b.jpg"] {
        media(&dir, name, 100_000);
    }
    fs::write(dir.0.join("c.jpg"), vec![1; 100_000]).unwrap();
    media(&dir, "singleton.jpg", 100_001);
    let mut worker = start_review(&dir);
    let deadline = Instant::now() + Duration::from_secs(10);
    while worker.state.hashing.completed < 2 {
        assert!(Instant::now() < deadline && worker.state.hashing.active);
        worker.hash_step().unwrap();
    }
    let pending = worker
        .catalog
        .pending(0)
        .unwrap()
        .into_iter()
        .map(|id| worker.catalog.pending_file(id).unwrap().unwrap().file.path)
        .collect::<Vec<_>>();
    assert_eq!(worker.state.hashing.completed_bytes, 200_000);
    assert_eq!(worker.state.hashing.total_bytes, 400_001);
    assert!(pending.contains(&dir.0.join("c.jpg")));
    assert!(pending.contains(&dir.0.join("singleton.jpg")));
    finish_hashing(&mut worker);
    assert_eq!(worker.state.hashing.completed, 4);
}

#[test]
fn hard_links_are_identified_without_combining_decisions() {
    let dir = Fixture::new();
    let original = media(&dir, "original.jpg", 32);
    fs::hard_link(original.path, dir.0.join("linked.jpg")).unwrap();
    let mut worker = start_review(&dir);
    finish_hashing(&mut worker);
    let origin = worker.state.current.as_ref().unwrap().token;
    worker.show_copies(origin, CopyDirection::First).unwrap();
    let row = &worker.state.copies.as_ref().unwrap().rows[0];
    assert_eq!(row.hard_link, original.stamp.object.is_some());
    decide(&mut worker, Decision::Keep);
    assert_eq!(worker.state.remaining, 1);
    assert_ne!(worker.state.current.as_ref().unwrap().token.id, origin.id);
}
