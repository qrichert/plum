//! Confirm a single decision for the media in a folder.

use std::sync::Arc;

use eframe::egui::{self, Button, Checkbox, Id, Modal, Ui};

use crate::catalog::{PreparedFolder, format_size};
use crate::library::Command;
use crate::review::Decision;

pub fn show(ui: &Ui, prepared: &Arc<PreparedFolder>, busy: bool) -> Option<Command> {
    let mut recursive = prepared.recursive;
    let modal = Modal::new(Id::unique("folder decision")).show(ui.ctx(), |ui| {
        ui.set_width(340.0);
        let (heading, action) = match prepared.decision {
            Decision::Keep => ("Keep files in this folder?", "Keep files"),
            Decision::Skip => ("Skip files in this folder?", "Skip files"),
            Decision::Delete => ("Mark files for deletion?", "Mark for deletion"),
        };
        ui.heading(heading);
        egui::ScrollArea::vertical()
            .max_height((ui.ctx().content_rect().height() * 0.2).min(100.0))
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.add(egui::Label::new(prepared.folder.display().to_string()).wrap());
            });
        ui.add_enabled(!busy, Checkbox::new(&mut recursive, "Include subfolders"));
        let count = prepared.files.len();
        let noun = if count == 1 { "file" } else { "files" };
        ui.strong(format!("{count} {noun} · {}", format_size(prepared.bytes)));
        ui.add(
            egui::Label::new(
                "Only undecided and skipped media in checked folders are included. \
                 Review filters don’t apply. Kept and deleted files stay unchanged.",
            )
            .wrap(),
        );
        match prepared.decision {
            Decision::Keep => {}
            Decision::Skip => {
                ui.label("These files move to the end of the queue.");
            }
            Decision::Delete => {
                ui.label("Files stay on disk until moved to Trash.");
            }
        }
        ui.horizontal_wrapped(|ui| {
            let cancel = ui.add_enabled(!busy, Button::new("Cancel"));
            if !ui.memory(|memory| memory.areas().visible_last_frame(&ui.layer_id())) {
                cancel.request_focus();
            }
            // A press on one preview cannot confirm a different batch.
            let confirm = ui
                .push_id(Arc::as_ptr(prepared), |ui| {
                    ui.add_enabled(!busy && count > 0, Button::new(action))
                })
                .inner;
            (cancel.clicked(), confirm.clicked())
        })
        .inner
    });
    let (cancel, confirm) = modal.inner;
    if !busy && (modal.should_close() || cancel) {
        Some(Command::CancelFolder)
    } else if recursive != prepared.recursive {
        Some(Command::PrepareFolder(
            prepared.origin,
            prepared.decision,
            recursive,
        ))
    } else if confirm {
        Some(Command::ConfirmFolder(Arc::clone(prepared)))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::catalog::{Catalog, Sort};
    use crate::identity::Observation;
    use crate::test_support::{Fixture, click_widgets};

    #[test]
    fn confirmation_uses_the_displayed_batch_only_while_idle() {
        for (decision, label) in [
            (Decision::Keep, "Keep files"),
            (Decision::Skip, "Skip files"),
            (Decision::Delete, "Mark for deletion"),
        ] {
            let batch = preview(decision);
            assert!(matches!(
                click(&batch, false, label),
                Some(Command::ConfirmFolder(actual)) if Arc::ptr_eq(&actual, &batch)
            ));
            assert!(click(&batch, true, label).is_none());
        }
    }

    #[test]
    fn empty_folder_can_change_scope_but_cannot_be_confirmed() {
        let mut batch = preview(Decision::Skip);
        let empty = Arc::get_mut(&mut batch).unwrap();
        empty.files.clear();
        empty.bytes = 0;
        assert!(click(&batch, false, "Skip files").is_none());
        for recursive in [false, true] {
            Arc::get_mut(&mut batch).unwrap().recursive = recursive;
            assert!(matches!(
                click(&batch, false, "Include subfolders"),
                Some(Command::PrepareFolder(origin, Decision::Skip, scope))
                    if origin == batch.origin && scope != recursive
            ));
        }
    }

    #[test]
    fn cancel_and_escape_dismiss_the_preview() {
        let batch = preview(Decision::Keep);
        assert!(matches!(
            click(&batch, false, "Cancel"),
            Some(Command::CancelFolder)
        ));
        let context = egui::Context::default();
        let mut command = None;
        let mut draw = |ui: &mut Ui| command = show(ui, &batch, false);
        context
            .run_ui(egui::RawInput::default(), &mut draw)
            .drop_without_applying_deltas();
        let input = egui::RawInput {
            events: vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };
        context.run_ui(input, draw).drop_without_applying_deltas();
        assert!(matches!(command, Some(Command::CancelFolder)));
    }

    #[test]
    fn long_path_leaves_the_scope_and_actions_visible_at_minimum_size() {
        let mut batch = preview(Decision::Delete);
        Arc::get_mut(&mut batch)
            .unwrap()
            .folder
            .push("Album/".repeat(150));
        let context = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(430.0, 360.0));
        let input = egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        let draw = |ui: &mut Ui| {
            show(ui, &batch, false);
        };
        context
            .run_ui(input.clone(), draw)
            .drop_without_applying_deltas();
        let frame = context.run_ui(input, draw);
        let path = batch.folder.display().to_string();
        let labels = [
            "Include subfolders",
            "1 file · 1.5 KB",
            "Review filters don’t apply.",
            "Files stay on disk until moved to Trash.",
            "Cancel",
            "Mark for deletion",
        ];
        let mut visible = Vec::new();
        let mut scrollable = false;
        for clipped in &frame.shapes {
            if let egui::Shape::Text(text) = &clipped.shape {
                let bounds = egui::Rect::from_min_size(text.pos, text.galley.size());
                if text.galley.text() == path {
                    scrollable = bounds.height() > clipped.clip_rect.height();
                } else if screen.intersect(clipped.clip_rect).contains_rect(bounds) {
                    visible.push(text.galley.text().to_owned());
                }
            }
        }
        frame.drop_without_applying_deltas();
        assert!(scrollable);
        for label in labels {
            assert!(visible.iter().any(|text| text.contains(label)), "{label}");
        }
    }

    fn click(batch: &Arc<PreparedFolder>, busy: bool, label: &str) -> Option<Command> {
        // Opening the modal gives egui a sizing pass before the click.
        let mut open = false;
        click_widgets(egui::vec2(430.0, 360.0), &["Open", label], |ui| {
            if !open {
                open = ui.button("Open").clicked();
            }
            if open { show(ui, batch, busy) } else { None }
        })
    }

    fn preview(decision: Decision) -> Arc<PreparedFolder> {
        let fixture = Fixture::new();
        let mut catalog = Catalog::open(&fixture.database()).unwrap();
        catalog
            .add(std::slice::from_ref(&fixture.0), false)
            .unwrap();
        let path = fixture.0.join("Frame.jpg");
        fs::write(&path, [0; 1500]).unwrap();
        catalog.merge(&[Observation::read(&path).unwrap()]).unwrap();
        let origin = catalog
            .next_candidate(Sort::Path, None, false)
            .unwrap()
            .unwrap();
        Arc::new(catalog.prepare_folder(origin, decision, false).unwrap())
    }
}
