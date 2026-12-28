//! Keep thumbnail work off the UI and review player threads.

use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread;

use eframe::egui::{
    self, Align, Color32, ColorImage, Context, Rect, Response, Sense, Stroke, TextureHandle, Ui,
    vec2,
};

use super::{CANVAS, SECONDARY, SURFACE, rejected, saved_actions};
use crate::catalog::{IndexedFile, Saved, Selection, format_size};
use crate::external::Launcher;
use crate::library::{Command, Inspection, Page, SavedAction, Snapshot};
use crate::player::thumbnail::Decoder;

const BLUE: Color32 = Color32::from_rgb(25, 157, 255);

#[derive(Default)]
pub struct Grid {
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
    pub(super) fn update(&mut self, ctx: &Context, state: &Snapshot) {
        let rows = if state.grid_view
            && !state.scanning
            && matches!(state.page, Page::Kept | Page::Skipped | Page::Rejected)
        {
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

    pub(super) fn card(
        &mut self,
        ui: &mut Ui,
        row: &Saved,
        state: &Snapshot,
        busy: bool,
        launcher: &mut Launcher,
        command: &mut Option<Command>,
    ) {
        let background = ui.painter().add(egui::Shape::Noop);
        let inspecting = state.inspection.is_some();
        let card = egui::Frame::new().inner_margin(14).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.style_mut().interaction.selectable_labels = false;
            self.thumbnail(ui, row, state.scanning);
            filename(ui, row);
            ui.spacing_mut().item_spacing.y = 3.0;
            ui.vertical_centered(|ui| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
                if let Some(details) = &row.rejection {
                    rejected::file_details(ui, details, inspecting);
                } else {
                    ui.label(
                        egui::RichText::new(format_size(row.file.stamp.size))
                            .size(12.0)
                            .color(SECONDARY),
                    );
                }
            });
        });
        let rect = card.response.rect;
        let selectable = !busy && !state.scanning && !inspecting;
        let sense = if busy { Sense::hover() } else { Sense::click() };
        let tile = ui.interact(rect, ui.scope_id().with("tile"), sense);
        let path = row.file.path.display();
        tile.widget_info(|| {
            egui::WidgetInfo::selected(
                egui::Role::ListBoxOption,
                selectable,
                row.selected,
                format!("Select file {path}"),
            )
        });
        if tile.gained_focus() {
            tile.scroll_to_me(None);
        }
        if selectable && tile.clicked() {
            let path = row.file.path.clone();
            *command = Some(if !ui.input(|i| i.modifiers.command) {
                Command::SelectOnly(state.page, row.token, path)
            } else if state.page == Page::Rejected {
                Command::Select(Selection::File(row.token, path), !row.selected)
            } else {
                Command::Saved(SavedAction::File(row.token, path, !row.selected))
            });
        }
        let direct = matches!(
            state.inspection,
            Some(Inspection::Ready { direct: true, .. })
        );
        let active = if direct {
            false
        } else {
            let corner = menu_button(ui, &tile, row, busy);
            let popup = egui::Popup::menu(&corner);
            if (tile.secondary_clicked() || corner.secondary_clicked()) && !busy {
                egui::Popup::open_id(ui.ctx(), egui::Popup::default_response_id(&corner));
            }
            popup
                .show(|ui| {
                    saved_actions(ui, row, state, busy, launcher, command);
                })
                .is_some()
                || corner.hovered()
                || corner.has_focus()
        };
        if active || row.selected || tile.hovered() || tile.has_focus() {
            ui.painter()
                .set(background, egui::Shape::rect_filled(rect, 10, SURFACE));
        }
        paint_selection(ui, &tile, row.selected);
        tile.on_hover_text(path.to_string());
    }

    fn thumbnail(&mut self, ui: &mut Ui, row: &Saved, scanning: bool) {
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

fn filename(ui: &mut Ui, row: &Saved) {
    let path = &row.file.path;
    let name = path
        .file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy();
    let font = egui::TextStyle::Body.resolve(ui.style());
    let color = ui.visuals().text_color();
    let width = ui.available_width();
    let mut job = egui::text::LayoutJob::simple(name.into_owned(), font, color, width);
    job.wrap.max_rows = 2;
    job.halign = Align::Center;
    let text = ui.painter().layout_job(job);
    // Reserve both lines so sizes align across the row.
    let height = 2.0 * ui.text_style_height(&egui::TextStyle::Body);
    let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let position = rect.center_bottom() - vec2(0.0, text.size().y);
    ui.painter().galley(position, text, color);
}

fn menu_button(ui: &Ui, tile: &Response, row: &Saved, busy: bool) -> Response {
    let center = tile.rect.right_top() + vec2(-16.0, 16.0);
    let rect = Rect::from_center_size(center, vec2(27.0, 27.0));
    let sense = if busy { Sense::hover() } else { Sense::click() };
    let corner = ui.interact(rect, ui.scope_id().with("actions"), sense);
    corner.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::Role::Button,
            !busy,
            format!("File actions for {}", row.file.path.display()),
        )
    });
    if corner.gained_focus() {
        tile.scroll_to_me(None);
    }
    if row.selected
        || tile.hovered()
        || tile.has_focus()
        || corner.hovered()
        || corner.has_focus()
        || egui::Popup::menu(&corner).is_open()
    {
        ui.painter().circle_filled(center, 11.0, BLUE);
        for offset in [-5.0, 0.0, 5.0] {
            ui.painter()
                .circle_filled(center + vec2(offset, 0.0), 1.6, CANVAS);
        }
        if corner.has_focus() || corner.hovered() {
            ui.painter()
                .circle_stroke(center, 11.5, (1.5, Color32::WHITE));
        }
    }
    corner
}

fn paint_selection(ui: &Ui, tile: &Response, selected: bool) {
    let rect = tile.rect;
    if selected || tile.has_focus() {
        let color = if tile.has_focus() {
            Color32::WHITE
        } else {
            BLUE
        };
        ui.painter()
            .rect_stroke(rect, 10, (2.0, color), egui::StrokeKind::Inside);
    }
    if selected {
        let center = rect.min + vec2(15.0, 15.0);
        ui.painter().circle_filled(center, 10.0, BLUE);
        ui.painter().line(
            vec![
                center + vec2(-5.0, 0.0),
                center + vec2(-1.0, 4.0),
                center + vec2(5.0, -4.0),
            ],
            Stroke::new(2.0, CANVAS),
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
        catalog.add(std::slice::from_ref(&dir.0), false).unwrap();
        let file = Observation::read(&path).unwrap();
        catalog.merge(std::slice::from_ref(&file)).unwrap();
        catalog
            .decide(catalog.current(1).unwrap().unwrap(), Decision::Keep)
            .unwrap();
        let mut state = Snapshot {
            page: Page::Kept,
            grid_view: true,
            rows: catalog.saved(Decision::Keep, 0, 1).unwrap(),
            ..Snapshot::default()
        };
        let token = state.rows[0].token;
        state.rows[0].file.path = dir.0.join("renamed.jpg");
        let ctx = Context::default();
        let (jobs, _requests) = mpsc::channel();
        let (send, results) = mpsc::channel();
        let mut grid = Grid {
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
