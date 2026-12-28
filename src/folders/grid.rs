//! Keep thumbnail work off the UI and review player threads.

use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread;

use eframe::egui::{self, ColorImage, Context, TextureHandle, Ui, vec2};

use super::{CANVAS, SECONDARY};
use crate::catalog::{IndexedFile, Saved};
use crate::library::{Page, Snapshot};
use crate::player::thumbnail::Decoder;

#[derive(Default)]
pub struct Grid {
    kept: bool,
    skipped: bool,
    rejected: bool,
    worker: Option<Worker>,
    previews: HashMap<i64, Preview>,
}

struct Worker {
    jobs: Sender<IndexedFile>,
    results: Receiver<PreviewResult>,
    busy: bool,
}

struct PreviewResult {
    source: IndexedFile,
    image: Option<ColorImage>,
}

struct Preview {
    source: IndexedFile,
    texture: Option<TextureHandle>,
}

impl Grid {
    pub(super) fn toggle(&mut self, ui: &mut Ui, page: Page, busy: bool) {
        let grid = match page {
            Page::Kept => &mut self.kept,
            Page::Skipped => &mut self.skipped,
            Page::Rejected => &mut self.rejected,
            _ => return,
        };
        ui.add_enabled_ui(!busy, |ui| {
            ui.selectable_value(grid, false, "List");
            ui.selectable_value(grid, true, "Grid");
        });
    }

    pub(super) const fn enabled(&self, page: Page) -> bool {
        match page {
            Page::Kept => self.kept,
            Page::Skipped => self.skipped,
            Page::Rejected => self.rejected,
            _ => false,
        }
    }

    pub(super) fn update(&mut self, ctx: &Context, state: &Snapshot) {
        let rows = if self.enabled(state.page) && !state.scanning {
            &state.rows[..]
        } else {
            &[]
        };
        // A refresh can rename a file without changing its revision.
        let current = |source: &IndexedFile| {
            rows.iter()
                .any(|row| row.available && row.token == source.token && row.file == source.file)
        };
        self.previews.retain(|_, preview| current(&preview.source));
        let Some(worker) = &mut self.worker else {
            return;
        };
        match worker.results.try_recv() {
            Ok(PreviewResult { source, image }) => {
                worker.busy = false;
                if current(&source) {
                    let texture = image.map(|image| {
                        ctx.load_texture("thumbnail", image, egui::TextureOptions::LINEAR)
                    });
                    self.previews
                        .insert(source.token.id, Preview { source, texture });
                }
            }
            Err(TryRecvError::Disconnected) => self.worker = None,
            Err(TryRecvError::Empty) => {}
        }
    }

    pub(super) fn show(&mut self, ui: &mut Ui, row: &Saved, scanning: bool) {
        let width = ui.available_width();
        let (rect, _) =
            ui.allocate_exact_size(vec2(width, width * 9.0 / 16.0), egui::Sense::hover());
        if !ui.is_rect_visible(rect) {
            return;
        }
        let label = if !row.available {
            "Unavailable"
        } else if scanning {
            "Scanning…"
        } else if let Some(preview) = self.previews.get(&row.token.id) {
            if let Some(texture) = &preview.texture {
                egui::Image::new(texture)
                    .corner_radius(4)
                    .paint_at(ui, rect);
                return;
            }
            "No preview"
        } else {
            // PERF: Only request visible cards, one at a time. Scrolling
            // away never leaves a backlog of reads on a removable drive.
            let worker = self
                .worker
                .get_or_insert_with(|| Worker::start(ui.ctx().clone()));
            if !worker.busy {
                worker.busy = worker
                    .jobs
                    .send(IndexedFile {
                        token: row.token,
                        file: row.file.clone(),
                    })
                    .is_ok();
            }
            "Loading…"
        };
        ui.painter().rect_filled(rect, 4, CANVAS);
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            label,
            egui::FontId::default(),
            SECONDARY,
        );
    }
}

impl Worker {
    fn start(ctx: Context) -> Self {
        let (jobs, requests) = mpsc::channel::<IndexedFile>();
        let (send, results) = mpsc::channel();
        thread::spawn(move || {
            let mut decoder = Decoder::new().ok();
            for source in requests {
                let image = decoder
                    .as_mut()
                    .and_then(|decoder| decoder.thumbnail(&source.file).ok());
                if send.send(PreviewResult { source, image }).is_err() {
                    break;
                }
                ctx.request_repaint();
            }
        });
        Self {
            jobs,
            results,
            busy: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::catalog::Catalog;
    use crate::identity::Observation;
    use crate::review::Decision;
    use crate::test_support::Fixture;

    #[test]
    fn a_late_result_cannot_replace_the_preview_of_a_renamed_file() {
        let dir = Fixture::new();
        let path = dir.0.join("original.jpg");
        fs::write(&path, []).unwrap();
        let mut catalog = Catalog::open(&dir.database()).unwrap();
        let file = Observation::read(&path).unwrap();
        catalog.merge(std::slice::from_ref(&file)).unwrap();
        catalog
            .decide(catalog.current(1).unwrap().unwrap(), Decision::Keep)
            .unwrap();
        let mut state = Snapshot {
            page: Page::Kept,
            rows: catalog.saved(Decision::Keep, 0, 1).unwrap(),
            ..Snapshot::default()
        };
        let token = state.rows[0].token;
        state.rows[0].file.path = dir.0.join("renamed.jpg");
        let ctx = Context::default();
        let (jobs, _requests) = mpsc::channel();
        let (send, results) = mpsc::channel();
        let mut grid = Grid {
            kept: true,
            worker: Some(Worker {
                jobs,
                results,
                busy: true,
            }),
            ..Grid::default()
        };
        send.send(PreviewResult {
            source: IndexedFile { token, file },
            image: None,
        })
        .unwrap();
        grid.update(&ctx, &state);
        assert!(grid.previews.is_empty());
        send.send(PreviewResult {
            source: IndexedFile {
                token,
                file: state.rows[0].file.clone(),
            },
            image: Some(ColorImage::filled([2, 2], egui::Color32::RED)),
        })
        .unwrap();
        grid.update(&ctx, &state);
        assert!(grid.previews[&token.id].texture.is_some());
        state.page = Page::Review;
        grid.update(&ctx, &state);
        assert!(grid.previews.is_empty());
    }
}
