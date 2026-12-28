use std::time::Duration;

use eframe::egui::{
    self, Align, Button, Color32, Frame, Layout, Margin, Rect, RichText, ScrollArea, Stroke,
    TextWrapMode, Ui, UiBuilder, vec2,
};

use crate::catalog::{DuplicateExport, HashSpeed, Saved, Sort};
use crate::desktop::{BORDER, CANVAS, LibraryUi, SECONDARY, SURFACE};
use crate::external::Launcher;
use crate::library::{Command, Inspection, PAGE_SIZE, Page, PathExport, SavedAction, Snapshot};
use crate::review::Decision;
use crate::scan::{Source, Status};

mod filters;
mod grid;
mod rejected;
mod scroll;

pub use filters::is_open as filters_open;
pub use grid::Grid;

const SORT_WIDTH: f32 = 130.0;
const WARNING: Color32 = Color32::from_rgb(244, 191, 131);

/// Show the library controls and return the space below them on Review.
pub fn show(
    ui: &mut Ui,
    state: &Snapshot,
    busy: bool,
    launcher: &mut Launcher,
    grid: &mut Grid,
) -> (Option<Rect>, Option<Command>) {
    crate::desktop::track_request(ui, busy && state.inspection.is_none());
    grid.update(ui.ctx(), state);
    let bounds = ui.max_rect();
    ui.painter().rect_filled(bounds, 0, CANVAS);
    let mut library = ui.new_child(
        UiBuilder::new()
            .id_salt("library")
            .max_rect(bounds)
            .layout(Layout::top_down(Align::Min)),
    );
    let mut command = None;
    let confirming = rejected::confirming(ui, state);
    let moving = matches!(state.inspection, Some(Inspection::Moving { .. }));
    let direct = matches!(
        state.inspection,
        Some(Inspection::Ready { direct: true, .. })
    );
    let navigation_busy = busy || confirming || moving || direct;
    let header = Frame::new()
        .fill(SURFACE)
        .inner_margin(Margin::symmetric(14, 8))
        .show(&mut library, |ui| {
            ui.set_width(ui.available_width());
            let refresh = navigation(ui, state, navigation_busy, &mut command);
            if let Some(error) = &state.error {
                if show_error(ui, error, navigation_busy) {
                    command = Some(Command::DismissError);
                }
            } else if let Some(error) = &launcher.error
                && show_error(ui, error, confirming || moving || direct)
            {
                launcher.error = None;
            }
            refresh
        });
    let content = Rect::from_min_max(
        egui::pos2(bounds.left(), header.response.rect.bottom() + 1.0),
        bounds.max,
    );
    ui.painter().hline(
        bounds.x_range(),
        content.top() - 0.5,
        Stroke::new(1.0, BORDER),
    );
    if state.page == Page::Review {
        return (Some(content), command);
    }

    let body = content.shrink2(vec2(16.0, 14.0));
    let mut panel = library.new_child(
        UiBuilder::new()
            .id_salt("library body")
            .max_rect(body)
            .layout(Layout::top_down(Align::Min)),
    );
    panel.set_clip_rect(panel.clip_rect().intersect(content));
    panel.spacing_mut().item_spacing.y = 7.0;
    match state.page {
        Page::Folders => folders(&mut panel, state, busy, &mut command),
        Page::Kept | Page::Skipped | Page::Rejected => {
            if matches!(state.page, Page::Kept | Page::Skipped) {
                panel.heading(if state.page == Page::Kept {
                    "Kept files"
                } else {
                    "Skipped files"
                });
                saved_selection(&mut panel, state, busy, &mut command);
            } else if !rejected::header(
                &mut panel,
                state,
                busy,
                confirming,
                &header.inner,
                &mut command,
            ) {
                return (None, command);
            }
            let blocked = confirming || rejected::confirming(&panel, state);
            saved_files(
                &mut panel,
                state,
                busy || blocked,
                launcher,
                grid,
                &mut command,
            );
        }
        Page::Review => unreachable!(),
    }
    (None, command)
}

fn saved_selection(ui: &mut Ui, state: &Snapshot, busy: bool, command: &mut Option<Command>) {
    if state.rows.is_empty() && state.saved_selected == 0 {
        return;
    }
    let enabled = !state.scanning && state.saved_selected > 0;
    let action = if state.page == Page::Skipped {
        "Unskip selected"
    } else {
        "Return selected to review"
    };
    ui.horizontal_wrapped(|ui| {
        ui.label(format!("{} selected", state.saved_selected));
        if ui.add_ready(busy, enabled, Button::new("Clear")).clicked() {
            *command = Some(Command::Saved(SavedAction::Clear));
        }
        if ui.add_ready(busy, enabled, Button::new(action)).clicked() {
            *command = Some(Command::Saved(SavedAction::ReturnSelected));
        }
    });
}

fn navigation(
    ui: &mut Ui,
    state: &Snapshot,
    busy: bool,
    command: &mut Option<Command>,
) -> egui::Response {
    // Keep all five tabs and Refresh together at minimum width.
    ui.spacing_mut().button_padding.x = if ui.available_width() < 520.0 {
        4.0
    } else {
        7.0
    };
    ui.spacing_mut().item_spacing = vec2(6.0, 5.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().interact_size.y = 27.0;
        for (page, label) in [
            (Page::Review, "Review"),
            (Page::Folders, "Folders"),
            (Page::Kept, "Kept"),
            (Page::Skipped, "Skipped"),
            (Page::Rejected, "Deleted"),
        ] {
            let selected = state.page == page;
            let button = Button::new(label)
                .selected(selected)
                .frame_when_inactive(selected)
                .corner_radius(6);
            if ui.add_ready(busy, true, button).clicked() && !selected {
                *command = Some(Command::Show(page));
            }
        }
        let refresh = ui.add_ready(busy, true, Button::new("Refresh").corner_radius(6));
        if refresh.clicked() {
            *command = Some(Command::Refresh);
        }

        if state.page == Page::Review {
            // The combo box expands past the row instead of wrapping.
            // Reserve room beside it for the wider active filter label.
            if ui.available_size_before_wrap().x < SORT_WIDTH + 100.0 {
                ui.end_row();
            }
            ui.scope(|ui| {
                if busy {
                    ui.block_input();
                }
                sort_order(ui, state.sort, command);
            });
            if let Some(filters) = filters::show(ui, state.filters, busy) {
                *command = Some(Command::Filter(filters));
            }
            let compact = ui.available_size_before_wrap().x < 240.0;
            let target = state.current.as_ref().map(|item| item.token);
            let pending = state.remaining > 0 || state.skipped > 0;
            if ui
                .add_ready(busy, pending, Button::new("First"))
                .on_hover_text("Jump to the first pending file (Home)")
                .clicked()
            {
                *command = Some(Command::Review(crate::Action::First, target));
            }
            if ui
                .add_ready(
                    busy,
                    pending,
                    Button::new(if compact { "R" } else { "Random" }),
                )
                .accessible_name("Random")
                .on_hover_text("Jump to a random pending file (R)")
                .clicked()
            {
                *command = Some(Command::Review(crate::Action::Random, target));
            }
        } else {
            filters::close(ui.ctx());
        }
        if state.scanning || state.found > 0 || state.problems > 0 {
            let prefix = if state.scanning { "Scanning… " } else { "" };
            let full = format!(
                "{prefix}{} found · {} unreadable",
                state.found, state.problems
            );
            let room = ui.available_size_before_wrap().x;
            // Keep both counts visible in two lines when First and
            // Random leave too little room for the scanning label.
            let text = if state.page == Page::Review && room < 130.0 {
                let suffix = if state.scanning { "…" } else { "" };
                format!(
                    "{} found{suffix}\n{} unreadable",
                    state.found, state.problems
                )
            } else {
                full.clone()
            };
            let status = RichText::new(text).size(12.0).color(if state.problems > 0 {
                WARNING
            } else {
                SECONDARY
            });
            if state.page != Page::Review {
                // Wrap the status as one unit so a count cannot sit
                // alone beside Refresh at the end of the first row.
                ui.add(egui::Label::new(status).extend())
                    .on_hover_text(full);
            } else if room >= 90.0 {
                ui.horizontal(|ui| ui.add(egui::Label::new(status).wrap()).on_hover_text(full));
            } else {
                ui.label(status).on_hover_text(full);
            }
        }
        refresh
    })
    .inner
}

fn sort_order(ui: &mut Ui, current: Sort, command: &mut Option<Command>) {
    let order_label = |sort| match sort {
        Sort::Largest => "Largest first",
        Sort::Newest => "Newest modified",
        Sort::Path => "Path order",
    };
    let label = order_label(current);
    let order = egui::ComboBox::from_id_salt("review order")
        .width(SORT_WIDTH)
        .selected_text(label)
        .show_ui(ui, |ui| {
            for sort in [Sort::Largest, Sort::Newest, Sort::Path] {
                if ui
                    .selectable_label(current == sort, order_label(sort))
                    .clicked()
                    && sort != current
                {
                    *command = Some(Command::Sort(sort));
                }
            }
        });
    order
        .response
        .accessible_name(format!("Review order · {label}"));
}

pub fn show_error(ui: &mut Ui, error: &str, busy: bool) -> bool {
    ui.horizontal_top(|ui| {
        let dismiss = ui.add_ready(busy, true, Button::new("Dismiss")).clicked();
        ScrollArea::vertical()
            .id_salt("library error")
            // Keep space for preview when the error needs a scrollbar.
            .min_scrolled_height(0.0)
            .max_height(40.0)
            .show(ui, |ui| {
                ui.add(egui::Label::new(RichText::new(error).color(WARNING)).wrap());
            });
        dismiss
    })
    .inner
}

fn folders(ui: &mut Ui, state: &Snapshot, busy: bool, command: &mut Option<Command>) {
    ScrollArea::vertical()
        .id_salt("sources")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if let Some(progress) = state.library_progress
                && progress.total > 0
            {
                let left = progress.total - progress.treated;
                // Round down so 100% requires a decision on every file.
                let percent = 100 * u128::from(progress.treated) / u128::from(progress.total);
                ui.heading("Library progress");
                // Only the visual fill uses a floating-point ratio.
                #[expect(clippy::cast_precision_loss)]
                let fraction = progress.treated as f32 / progress.total as f32;
                ui.add(egui::ProgressBar::new(fraction).desired_height(5.0));
                ui.add(
                    egui::Label::new(format!(
                        "{left} of {} left · {} skipped · {percent}% treated",
                        progress.total, progress.skipped
                    ))
                    .wrap(),
                );
                ui.label(format!("{} left of {} total",
                    crate::catalog::format_size(progress.remaining_bytes),
                    crate::catalog::format_size(progress.total_bytes)));
                ui.add(egui::Label::new(RichText::new(
                    "Includes unchecked and offline folders. Skipped files still need a decision."
                ).color(SECONDARY)).wrap());
                ui.add_space(6.0);
            }
            if let Some(bytes) = state.trashed_bytes {
                ui.add(egui::Label::new(format!(
                    "Moved to Trash over time · ≈ {}", crate::catalog::format_size(bytes)
                )).wrap()).on_hover_text(
                    "Plum subtracts a move when the same file returns to its original path and the full hashes match. \
                     Files without a full hash stay in the total. Files in Trash can still use disk space."
                );
                ui.add_space(6.0);
            }
            for exclude in [false, true] {
                source_group(ui, state, exclude, busy, command);
                ui.add_space(6.0);
            }
            duplicate_detection(ui, state, busy, command);
            if let Some(problem) = &state.last_problem {
                ui.collapsing("Last scan problem", |ui| {
                    ui.add(egui::Label::new(problem).wrap());
                });
            }
        });
}

fn duplicate_detection(ui: &mut Ui, state: &Snapshot, busy: bool, command: &mut Option<Command>) {
    let progress = &state.hashing;
    Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(12)
        .inner_margin(14)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.heading("Duplicate detection");
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let label = if progress.paused { "Resume" } else { "Pause" };
                    if ui.add_ready(busy, true, Button::new(label)).clicked() {
                        *command = Some(Command::HashPause(!progress.paused));
                    }
                });
            });
            ui.horizontal_wrapped(|ui| {
                for (speed, label) in [
                    (HashSpeed::Background, "Background"),
                    (HashSpeed::Fast, "Fast"),
                    (HashSpeed::Maximum, "Maximum"),
                ] {
                    let selected = speed == progress.speed;
                    if ui
                        .add_ready(busy, true, Button::new(label).selected(selected))
                        .clicked()
                        && !selected
                    {
                        *command = Some(Command::HashSpeed(speed));
                    }
                }
                let rate = match progress.speed.limit_mib() {
                    Some(rate) => format!("Up to {rate} MiB/s"),
                    None => "Uncapped".to_owned(),
                };
                ui.label(RichText::new(rate).color(SECONDARY));
            });
            hash_progress(ui, progress);
            ui.add(
                egui::Label::new(
                    RichText::new("Includes known files in unchecked folders.").color(SECONDARY),
                )
                .wrap(),
            );
            if let Some(totals) = state.duplicate_totals {
                let files = if totals.extra_files == 1 {
                    "file"
                } else {
                    "files"
                };
                crate::copies::show_totals(
                    ui,
                    totals,
                    &format!("{} extra {files}", totals.extra_files),
                );
                if let Some(mode) =
                    duplicate_export_menu(ui, !busy && !state.scanning && totals.extra_files > 0)
                {
                    *command = save_paths(PathExport::Duplicates(mode));
                }
            }
            if progress.waiting > 0 {
                ui.add(
                    egui::Label::new(format!("Files waiting for access · {}", progress.waiting))
                        .wrap(),
                );
            }
            if progress.errors > 0 {
                ui.add(
                    egui::Label::new(
                        RichText::new(format!(
                            "Read errors · {} · Use Refresh to retry.",
                            progress.errors
                        ))
                        .color(WARNING),
                    )
                    .wrap(),
                );
            }
        });
}

fn duplicate_export_menu(ui: &mut Ui, enabled: bool) -> Option<DuplicateExport> {
    let mut choice = None;
    crate::menu_button(ui, enabled, "Export duplicates…", |ui| {
        ui.set_width((ui.ctx().content_rect().width() - 48.0).min(282.0));
        ui.add(
            egui::Label::new(
                "One full path per line, including offline and unchecked folders. Marks stay unchanged.",
            )
            .wrap(),
        );
        ui.separator();
        if ui.button("All duplicate paths").clicked() {
            choice = Some(DuplicateExport::All);
            ui.close();
        }
        ui.separator();
        ui.weak("Leave one path out of each group");
        for (mode, label, hint) in [
            (
                DuplicateExport::OmitFirst,
                "Omit the first path in natural order",
                "Compare full paths, including folders. Sort 2 before 10.",
            ),
            (
                DuplicateExport::OmitShallowest,
                "Omit the shallowest path",
                "Prefer the fewest folders. Break ties by full path in natural order.",
            ),
        ] {
            if ui.button(label).on_hover_text(hint).clicked() {
                choice = Some(mode);
                ui.close();
            }
        }
    });
    choice
}

fn save_paths(source: PathExport) -> Option<Command> {
    let name = match source {
        PathExport::Saved(Decision::Keep) => "kept.txt",
        PathExport::Saved(Decision::Skip) => "skipped.txt",
        PathExport::Saved(Decision::Delete) => "deleted.txt",
        PathExport::Duplicates(DuplicateExport::All) => "duplicates.txt",
        PathExport::Duplicates(_) => "extra-copies.txt",
    };
    let title = match source {
        PathExport::Saved(_) => "Export all paths in this tab",
        PathExport::Duplicates(_) => "Export duplicate paths",
    };
    rfd::FileDialog::new()
        .set_title(title)
        .add_filter("Plain text", &["txt"])
        .set_file_name(name)
        .save_file()
        .map(|path| Command::ExportPaths(source, path))
}

fn hash_progress(ui: &mut Ui, progress: &crate::library::HashProgress) {
    if progress.total_bytes > 0 {
        // The current read is provisional until the hash is accepted.
        // Never show completion while the last file is being verified.
        let checked = progress.checked_bytes();
        let total = progress.total_bytes;
        let percent = if progress.completed == progress.total {
            100
        } else {
            (100 * u128::from(checked) / u128::from(total)).min(99)
        };
        #[expect(clippy::cast_precision_loss)]
        let fraction = checked as f32 / total as f32;
        ui.add(egui::ProgressBar::new(fraction).desired_height(5.0));
        ui.label(format!(
            "{} of {} · {percent}%",
            crate::catalog::format_size(checked),
            crate::catalog::format_size(total)
        ));
    }
    // Keep the file counts in place as measurements come and go.
    if progress.active {
        let rate = progress.bytes_per_second.map_or_else(
            || "Measuring speed…".to_owned(),
            |bytes| hash_rate_label(bytes, progress.eta),
        );
        ui.add(egui::Label::new(RichText::new(rate).color(SECONDARY)).wrap());
    }
    let status = if progress.paused {
        "Paused · "
    } else if progress.active {
        "Checking contents… "
    } else {
        ""
    };
    ui.add(
        egui::Label::new(format!(
            "{status}{} of {} files checked",
            progress.completed, progress.total
        ))
        .wrap(),
    );
    if let Some((read, total)) = progress.file_bytes {
        let read = crate::catalog::format_size(read);
        let total = crate::catalog::format_size(total);
        ui.label(format!("Current file · {read} of {total}"));
    }
}

fn hash_rate_label(bytes_per_second: u64, eta: Option<Duration>) -> String {
    // Keep decimal MB/s distinct from the binary speed cap.
    let tenths = bytes_per_second / 100_000;
    let rate = if tenths == 0 {
        "< 0.1 MB/s".to_owned()
    } else {
        format!("{}.{} MB/s", tenths / 10, tenths % 10)
    };
    let Some(eta) = eta else {
        return rate;
    };
    let seconds = eta.as_nanos().div_ceil(1_000_000_000).max(1);
    let minutes = seconds.div_ceil(60);
    let remaining = match (minutes / 60, minutes % 60) {
        _ if seconds < 60 => format!("{seconds} s"),
        (0, minutes) => format!("{minutes} min"),
        (hours, 0) => format!("{hours} h"),
        (hours, minutes) => format!("{hours} h {minutes} min"),
    };
    format!("{rate} · ETA ≈ {remaining}")
}

fn source_group(
    ui: &mut Ui,
    state: &Snapshot,
    exclude: bool,
    busy: bool,
    command: &mut Option<Command>,
) {
    Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(12)
        .inner_margin(14)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let (title, description) = if exclude {
                (
                    "Exclude",
                    "Checked exclusions take priority over included folders.",
                )
            } else {
                ("Include", "Review images and videos in checked folders.")
            };
            ui.push_id(title, |ui| {
                ui.horizontal(|ui| {
                    ui.heading(title);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let picker_title = if exclude {
                            "Choose folders to exclude"
                        } else {
                            "Choose folders to include"
                        };
                        if ui
                            .add_ready(busy, true, Button::new("Add folders…"))
                            .accessible_name(picker_title)
                            .clicked()
                            && let Some(paths) = rfd::FileDialog::new()
                                .set_title(picker_title)
                                .pick_folders()
                            && !paths.is_empty()
                        {
                            *command = Some(Command::Add { paths, exclude });
                        }
                    });
                });
                ui.add(egui::Label::new(RichText::new(description).color(SECONDARY)).wrap());
                for (source, status) in state
                    .sources
                    .iter()
                    .filter(|(source, _)| source.exclude == exclude)
                {
                    ui.separator();
                    ui.push_id(source.id, |ui| {
                        source_row(ui, source, *status, busy, command);
                    });
                }
            });
        });
}

fn source_row(
    ui: &mut Ui,
    source: &Source,
    status: Option<Status>,
    busy: bool,
    command: &mut Option<Command>,
) {
    ui.horizontal_top(|ui| {
        let path = source.path.display().to_string();
        let width = ui.available_width() - 72.0;
        ui.allocate_ui_with_layout(vec2(width, 0.0), Layout::top_down(Align::Min), |ui| {
            ui.set_width(width);
            ui.style_mut().wrap_mode = Some(TextWrapMode::Wrap);
            let mut enabled = source.enabled;
            let checkbox =
                ui.add_ready(busy, true, egui::Checkbox::new(&mut enabled, path.as_str()));
            if checkbox.changed() {
                *command = Some(Command::Toggle(source.id, enabled));
            }
            if checkbox.gained_focus() {
                checkbox.scroll_to_me(None);
            }
            let (description, color) = if !source.enabled {
                ("Unchecked", SECONDARY)
            } else if source.exclude {
                ("Excluded", SECONDARY)
            } else {
                source_status(source, status)
            };
            ui.add(egui::Label::new(RichText::new(description).size(12.0).color(color)).wrap());
        });
        let remove = ui
            .add_ready(busy, true, Button::new("Remove"))
            .accessible_name(format!("Remove {path}"));
        if remove.clicked() {
            *command = Some(Command::Remove(source.id));
        }
        if remove.gained_focus() {
            remove.scroll_to_me(None);
        }
    });
}

fn source_status(source: &Source, status: Option<Status>) -> (&'static str, Color32) {
    match status {
        Some(Status::Online) => ("Online", SECONDARY),
        Some(Status::Uncertain) if crate::identity::has_volume_id(&source.volume) => {
            ("Online · Trash verifies file contents", SECONDARY)
        }
        Some(Status::Uncertain) => ("No drive ID · Trash unavailable", WARNING),
        Some(Status::Offline) => ("Offline", WARNING),
        Some(Status::Unreadable) => ("Unreadable", WARNING),
        Some(Status::Replaced) => (
            "Folder replaced · Add it again to review this folder.",
            WARNING,
        ),
        Some(Status::WrongVolume) => (
            "Different drive here · Add it as a new folder to review its files.",
            WARNING,
        ),
        Some(Status::Excluded) => ("Excluded", SECONDARY),
        None => ("Waiting to scan", SECONDARY),
    }
}

fn saved_files(
    ui: &mut Ui,
    state: &Snapshot,
    busy: bool,
    launcher: &mut Launcher,
    grid: &mut Grid,
    command: &mut Option<Command>,
) {
    saved_toolbar(ui, state, busy, command);
    if state.rows.is_empty() {
        let empty = if state.page == Page::Rejected {
            "No deleted files yet."
        } else if state.page == Page::Skipped {
            "No skipped files yet."
        } else {
            "No kept files yet."
        };
        ui.label(RichText::new(empty).color(SECONDARY));
        return;
    }
    let inspecting = state.inspection.is_some();
    let tiled = state.grid_view;
    let request = scroll::show(ui, state, |ui, tops| {
        if state.offset == 0
            && let Some(Inspection::Ready { warnings, .. }) = state.inspection
        {
            rejected::warnings(ui, warnings);
        }
        // Deleted has no folder totals or selection during a scan.
        let grouped = state.page != Page::Rejected || !state.scanning;
        let mut previous_volume = None;
        // Folder headings span the full width, including in the grid.
        for group in state.rows.chunk_by(|left, right| {
            !grouped
                || (left.file.volume == right.file.volume
                    && left.file.path.parent() == right.file.path.parent())
        }) {
            let first = &group[0];
            if grouped && let Some(parent) = first.file.path.parent() {
                let volume = first.file.volume.as_str();
                ui.push_id((volume, parent), |ui| {
                    if previous_volume != Some(volume) {
                        drive_heading(ui, first, inspecting);
                    }
                    if let Some(details) = &first.rejection {
                        rejected::folder(ui, first, details, parent, busy, inspecting, command);
                    } else {
                        ui.add(egui::Label::new(parent.display().to_string()).wrap());
                    }
                });
                previous_volume = Some(volume);
            }
            if tiled {
                // Keep filenames legible in a narrow window.
                let mut columns = 1;
                let mut needed = 185.0;
                while needed + 185.0 + ui.spacing().item_spacing.x <= ui.available_width()
                    && columns < PAGE_SIZE
                {
                    columns += 1;
                    needed += 185.0 + ui.spacing().item_spacing.x;
                }
                for line in group.chunks(columns) {
                    tops.extend(std::iter::repeat_n(ui.cursor().top(), line.len()));
                    ui.columns(columns, |cells| {
                        for (cell, row) in cells.iter_mut().zip(line) {
                            saved_row(cell, row, state, busy, launcher, Some(grid), command);
                        }
                    });
                }
            } else {
                for row in group {
                    tops.push(ui.cursor().top());
                    saved_row(ui, row, state, busy, launcher, None, command);
                }
            }
        }
    });
    if !busy && command.is_none() && !egui::Popup::is_any_open(ui.ctx()) {
        *command = request;
    }
}

fn drive_heading(ui: &mut Ui, row: &Saved, inspecting: bool) {
    let file = &row.file;
    // A Linux bind mount can hide part of the relative path.
    let mount = file
        .path
        .ancestors()
        .nth(file.relative.components().count())
        .filter(|root| root.join(&file.relative) == file.path);
    let name = mount.map_or_else(
        || file.volume.clone(),
        |mount| {
            format!(
                "{} · {}",
                mount.display(),
                file.volume
                    .rsplit(':')
                    .next()
                    .unwrap_or_default()
                    .chars()
                    .take(8)
                    .collect::<String>()
            )
        },
    );
    let title = if let Some(details) = &row.rejection {
        let drive = rejected::group_size(details.drive, inspecting);
        format!("Drive {name}  ·  {drive}")
    } else {
        format!("Drive {name}")
    };
    ui.add(egui::Label::new(RichText::new(title).strong()).wrap())
        .on_hover_text(&file.volume);
}

fn saved_toolbar(ui: &mut Ui, state: &Snapshot, busy: bool, command: &mut Option<Command>) {
    ui.horizontal_wrapped(|ui| {
        if !matches!(
            state.inspection,
            Some(Inspection::Ready { direct: true, .. })
        ) {
            ui.scope(|ui| {
                if busy {
                    ui.block_input();
                }
                let mut tiled = state.grid_view;
                ui.selectable_value(&mut tiled, false, "List");
                ui.selectable_value(&mut tiled, true, "Grid");
                if tiled != state.grid_view {
                    *command = Some(Command::GridView(tiled));
                }
            });
        }
        if state.inspection.is_none() {
            if ui
                .add_ready(
                    busy,
                    !state.scanning && !state.rows.is_empty(),
                    Button::new("Export paths…"),
                )
                .on_hover_text("Save all paths in this tab, one per line")
                .clicked()
            {
                let decision = match state.page {
                    Page::Kept => Decision::Keep,
                    Page::Skipped => Decision::Skip,
                    Page::Rejected => Decision::Delete,
                    Page::Review | Page::Folders => unreachable!(),
                };
                *command = save_paths(PathExport::Saved(decision));
            }
            ui.label(
                RichText::new(format!(
                    "{} total",
                    crate::catalog::format_size(state.saved_bytes)
                ))
                .color(SECONDARY),
            );
        }
    });
}

fn saved_row(
    ui: &mut Ui,
    row: &Saved,
    state: &Snapshot,
    busy: bool,
    launcher: &mut Launcher,
    grid: Option<&mut Grid>,
    command: &mut Option<Command>,
) {
    // Keep focus on the same file when earlier rows leave the
    // window. A replacement must never inherit an ongoing press.
    let id = ui.make_persistent_id((row.token.id, row.token.revision, &row.file.path));
    ui.scope_builder(UiBuilder::new().scope_id(id), |ui| {
        if let Some(grid) = grid {
            grid.card(ui, row, state, busy, launcher, command);
            return;
        }
        Frame::new()
            .fill(SURFACE)
            .stroke(Stroke::new(1.0, BORDER))
            .corner_radius(10)
            .inner_margin(10)
            .show(ui, |ui| {
                ui.horizontal_top(|ui| {
                    let width = ui.available_width() - 125.0;
                    ui.allocate_ui_with_layout(
                        vec2(width, 0.0),
                        Layout::top_down(Align::Min),
                        |ui| {
                            ui.set_width(width);
                            saved_details(ui, row, state, busy, command);
                        },
                    );
                    ui.vertical(|ui| saved_actions(ui, row, state, busy, launcher, command));
                });
            });
    });
}

fn saved_details(
    ui: &mut Ui,
    row: &Saved,
    state: &Snapshot,
    busy: bool,
    command: &mut Option<Command>,
) {
    if let Some(details) = &row.rejection {
        rejected::file(ui, row, details, busy, state.inspection.is_some(), command);
        return;
    }
    if matches!(state.page, Page::Kept | Page::Skipped) {
        let path = row.file.path.to_string_lossy();
        ui.style_mut().wrap_mode = Some(TextWrapMode::Wrap);
        if let Some(selected) = file_checkbox(ui, &path, row.selected, busy, !state.scanning) {
            *command = Some(Command::Saved(SavedAction::File(
                row.token,
                row.file.path.clone(),
                selected,
            )));
        }
    } else {
        ui.add(egui::Label::new(row.file.path.display().to_string()).wrap());
    }
    let (text, color) = if row.available {
        ("Available", SECONDARY)
    } else {
        ("Unavailable", WARNING)
    };
    ui.label(RichText::new(text).size(12.0).color(color));
}

fn file_checkbox(
    ui: &mut Ui,
    path: &str,
    mut selected: bool,
    busy: bool,
    enabled: bool,
) -> Option<bool> {
    let checkbox = ui
        .add_ready(busy, enabled, egui::Checkbox::new(&mut selected, path))
        .accessible_name(format!("Select file {path}"));
    if checkbox.gained_focus() {
        checkbox.scroll_to_me(None);
    }
    checkbox.changed().then_some(selected)
}

fn saved_actions(
    ui: &mut Ui,
    row: &Saved,
    state: &Snapshot,
    busy: bool,
    launcher: &mut Launcher,
    command: &mut Option<Command>,
) {
    if matches!(
        state.inspection,
        Some(Inspection::Ready { direct: true, .. })
    ) {
        return;
    }
    let path = row.file.path.display();
    let (label, name) = match state.page {
        Page::Skipped => ("Unskip", format!("Unskip {path}")),
        Page::Rejected => ("Unmark", format!("Unmark {path}")),
        _ => ("Return to review", format!("Return {path} to review")),
    };
    let reset = ui
        .add_ready(busy, true, Button::new(label))
        .accessible_name(name);
    if reset.clicked() {
        *command = Some(Command::Reset(row.token, row.file.path.clone()));
        if state.grid_view {
            ui.close();
        }
    }
    if reset.gained_focus() {
        reset.scroll_to_me(None);
    }
    if state.page == Page::Kept {
        kept_folder_menu(ui, row, state, !busy && !state.scanning, command);
    }
    if row.available {
        let enabled = !busy && !launcher.pending();
        let action = if state.grid_view {
            ui.separator();
            ui.add_enabled_ui(enabled, |ui| crate::file_actions(ui, false))
                .inner
        } else {
            let (menu, action) = crate::file_menu(ui, enabled, false);
            if menu.gained_focus() {
                menu.scroll_to_me(None);
            }
            menu.accessible_name(format!("File actions for {path}"));
            action
        };
        if let Some(action) = action
            && let Some(request) = launcher.request(ui.ctx(), action, &row.file.path)
        {
            *command = Some(Command::External {
                page: state.page,
                token: row.token,
                request,
            });
        }
    }
}

fn kept_folder_menu(
    ui: &mut Ui,
    row: &Saved,
    state: &Snapshot,
    enabled: bool,
    command: &mut Option<Command>,
) {
    let menu = crate::menu_button(ui, enabled, "Select folder…", |ui| {
        ui.set_width((ui.ctx().content_rect().width() - 48.0).min(440.0));
        ui.label("Includes files in subfolders.");
        // Leave room for the menu title and the invoking
        // row when a deep path needs scrolling.
        ScrollArea::vertical()
            .max_height((ui.ctx().content_rect().height() * 0.43).min(320.0))
            .show(ui, |ui| {
                for folder in state.kept_folders(row) {
                    let choice = ui.add(
                        Button::new(folder.display().to_string())
                            .frame_when_inactive(false)
                            .wrap(),
                    );
                    if choice.gained_focus() {
                        choice.scroll_to_me(None);
                    }
                    if choice.clicked() {
                        *command = Some(Command::Saved(SavedAction::Folder(
                            row.token,
                            row.file.path.clone(),
                            folder.to_owned(),
                        )));
                        ui.close();
                    }
                }
            });
    })
    .accessible_name(format!("Select folder for {}", row.file.path.display()));
    if menu.gained_focus() {
        menu.scroll_to_me(None);
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use egui::accesskit::{Action, ActionRequest, NodeId, TreeId};

    use super::*;
    use crate::catalog::{Catalog, ReviewFilters, Selection};
    use crate::identity::Observation;
    use crate::scan::MediaKind;
    use crate::test_support::{Fixture, click_widgets};

    #[test]
    fn folders_can_open_review_while_scanning() {
        let state = Snapshot {
            scanning: true,
            found: 1,
            remaining: 1,
            ..Snapshot::default()
        };
        assert!(matches!(
            click(&state, false, "Review"),
            Some(Command::Show(Page::Review))
        ));
    }

    #[test]
    fn first_is_available_in_narrow_reviews_with_pending_work() {
        let mut state = Snapshot {
            page: Page::Review,
            remaining: 3,
            ..Snapshot::default()
        };
        assert!(matches!(
            click(&state, false, "First"),
            Some(Command::Review(crate::Action::First, None))
        ));
        assert!(click(&state, true, "First").is_none());
        state.remaining = 0;
        assert!(click(&state, false, "First").is_none());
    }

    #[test]
    fn random_is_available_when_only_skips_remain() {
        let state = Snapshot {
            page: Page::Review,
            skipped: 2,
            ..Snapshot::default()
        };
        assert!(matches!(
            click(&state, false, "Random"),
            Some(Command::Review(crate::Action::Random, None))
        ));
        assert!(click(&state, true, "Random").is_none());
    }

    #[test]
    fn skipped_tab_is_accessible_before_the_review_ends() {
        let mut state = Snapshot {
            page: Page::Review,
            remaining: 1,
            ..Snapshot::default()
        };
        assert!(matches!(
            click(&state, false, "Skipped"),
            Some(Command::Show(Page::Skipped))
        ));
        state.page = Page::Skipped;
        let (frame, _) = draw(&egui::Context::default(), &state, Vec::new());
        assert!(has_text(&frame, "No skipped files yet."));
        frame.drop_without_applying_deltas();
    }

    #[test]
    fn filters_are_only_visible_on_the_library_review_page() {
        for page in [
            Page::Review,
            Page::Folders,
            Page::Kept,
            Page::Skipped,
            Page::Rejected,
        ] {
            let state = Snapshot {
                page,
                ..Snapshot::default()
            };
            let (frame, command) = draw(&egui::Context::default(), &state, Vec::new());
            assert!(command.is_none());
            assert_eq!(has_text(&frame, "Filters"), page == Page::Review);
            frame.drop_without_applying_deltas();
        }
    }

    #[test]
    fn filter_toggles_apply_immediately_and_stay_open_across_worker_updates() {
        let mut state = Snapshot {
            page: Page::Review,
            ..Snapshot::default()
        };
        let context = egui::Context::default();
        context.enable_accesskit();
        open_filters(&context, &state);
        for (label, kind, duplicates) in [
            ("Videos", Some(MediaKind::Video), false),
            ("Duplicates only", Some(MediaKind::Video), true),
            ("Both", None, true),
        ] {
            let (frame, _) = draw(&context, &state, Vec::new());
            let toggle = node(&frame, label);
            assert!(!has_text(&frame, "Apply"));
            frame.drop_without_applying_deltas();
            let (frame, command) = draw(&context, &state, vec![access(Action::Click, toggle)]);
            frame.drop_without_applying_deltas();
            let expected = ReviewFilters::parse(kind, "", "", duplicates).unwrap();
            assert!(matches!(command, Some(Command::Filter(filters)) if filters == expected));
            context
                .run_ui(input(Vec::new()), |ui| {
                    assert!(
                        show_list(ui, &state, true, &mut Launcher::new())
                            .1
                            .is_none()
                    );
                })
                .drop_without_applying_deltas();
            assert!(filters_open(&context));
            state.filters = expected;
        }
    }

    #[test]
    fn size_filters_wait_for_focus_loss_and_do_not_apply_partial_numbers() {
        let mut state = Snapshot {
            page: Page::Review,
            ..Snapshot::default()
        };
        let context = egui::Context::default();
        context.enable_accesskit();
        open_filters(&context, &state);
        for text in ["5", "00"] {
            let (frame, command) = draw(&context, &state, vec![egui::Event::Text(text.into())]);
            frame.drop_without_applying_deltas();
            assert!(command.is_none());
        }
        let (frame, command) = draw(&context, &state, vec![key(egui::Key::Tab, true)]);
        frame.drop_without_applying_deltas();
        let expected = ReviewFilters::parse(None, "500", "", false).unwrap();
        assert!(matches!(command, Some(Command::Filter(filters)) if filters == expected));
        assert!(filters_open(&context));
        context
            .run_ui(input(Vec::new()), |ui| {
                assert!(
                    show_list(ui, &state, true, &mut Launcher::new())
                        .1
                        .is_none()
                );
            })
            .drop_without_applying_deltas();
        state.filters = expected;
        let (frame, command) = draw(
            &context,
            &state,
            vec![egui::Event::Text("600".into()), key(egui::Key::Enter, true)],
        );
        frame.drop_without_applying_deltas();
        let expected = ReviewFilters::parse(None, "500", "600", false).unwrap();
        assert!(matches!(command, Some(Command::Filter(filters)) if filters == expected));
        assert!(!filters_open(&context));
    }

    #[test]
    fn closing_filters_by_clicking_outside_commits_a_valid_size() {
        let state = Snapshot {
            page: Page::Review,
            ..Snapshot::default()
        };
        let context = egui::Context::default();
        context.enable_accesskit();
        open_filters(&context, &state);
        let (frame, command) = draw(&context, &state, vec![egui::Event::Text("42".into())]);
        frame.drop_without_applying_deltas();
        assert!(command.is_none());
        let pos = egui::pos2(10.0, 340.0);
        let mut applied = Vec::new();
        for pressed in [true, false] {
            let (frame, command) = draw(
                &context,
                &state,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
            frame.drop_without_applying_deltas();
            if let Some(Command::Filter(filters)) = command {
                applied.push(filters);
            }
        }
        assert_eq!(
            applied,
            [ReviewFilters::parse(None, "42", "", false).unwrap()]
        );
        assert!(!filters_open(&context));
    }

    #[test]
    fn invalid_size_edits_do_not_block_toggles_or_clear_committed_bounds() {
        let mut state = Snapshot {
            page: Page::Review,
            ..Snapshot::default()
        };
        let context = egui::Context::default();
        context.enable_accesskit();
        open_filters(&context, &state);
        let (frame, _) = draw(&context, &state, vec![egui::Event::Text("-1".into())]);
        let images = node(&frame, "Images");
        frame.drop_without_applying_deltas();
        let (frame, command) = draw(&context, &state, vec![access(Action::Click, images)]);
        let error = ReviewFilters::parse(None, "-1", "", false).unwrap_err();
        let visible = has_text(&frame, error);
        frame.drop_without_applying_deltas();
        let expected = ReviewFilters::parse(Some(MediaKind::Image), "", "", false).unwrap();
        assert!(matches!(command, Some(Command::Filter(filters)) if filters == expected));
        assert!(visible);
        state.filters = expected;
        let (frame, command) = draw(&context, &state, vec![key(egui::Key::Escape, true)]);
        frame.drop_without_applying_deltas();
        assert!(command.is_none());
        assert!(!filters_open(&context));
    }

    #[test]
    fn invalid_bounds_keep_the_popup_open_and_escape_discards_the_draft() {
        let state = Snapshot {
            page: Page::Review,
            ..Snapshot::default()
        };
        let context = egui::Context::default();
        context.enable_accesskit();
        open_filters(&context, &state);
        let (frame, command) = draw(
            &context,
            &state,
            vec![
                egui::Event::Text("-1".to_owned()),
                key(egui::Key::Enter, true),
            ],
        );
        assert!(command.is_none());
        assert!(filters_open(&context));
        assert!(has_text(
            &frame,
            ReviewFilters::parse(None, "-1", "", false).unwrap_err()
        ));
        frame.drop_without_applying_deltas();

        let (frame, command) = draw(&context, &state, vec![key(egui::Key::Escape, true)]);
        assert!(command.is_none());
        assert!(!filters_open(&context));
        frame.drop_without_applying_deltas();
        open_filters(&context, &state);
        let (frame, command) = draw(
            &context,
            &state,
            vec![
                egui::Event::Text("500.25".to_owned()),
                key(egui::Key::Enter, false),
                key(egui::Key::Enter, true),
            ],
        );
        let expected = ReviewFilters::parse(None, "500.25", "", false).unwrap();
        assert!(matches!(command, Some(Command::Filter(filters)) if filters == expected));
        assert!(!filters_open(&context));
        frame.drop_without_applying_deltas();
    }

    #[test]
    fn closing_mouse_opened_filters_returns_space_to_playback() {
        let state = Snapshot {
            page: Page::Review,
            ..Snapshot::default()
        };
        let context = egui::Context::default();
        let (frame, _) = draw(&context, &state, Vec::new());
        let pos = frame
            .shapes
            .iter()
            .find_map(|shape| {
                if let egui::Shape::Text(text) = &shape.shape
                    && text.galley.text() == "Filters"
                {
                    return Some(text.pos + text.galley.size() * 0.5);
                }
                None
            })
            .unwrap();
        frame.drop_without_applying_deltas();
        let click = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        for events in [
            vec![egui::Event::PointerMoved(pos), click(true)],
            vec![click(false)],
        ] {
            draw(&context, &state, events)
                .0
                .drop_without_applying_deltas();
        }
        assert!(filters_open(&context));
        draw(&context, &state, vec![key(egui::Key::Escape, true)])
            .0
            .drop_without_applying_deltas();
        context
            .run_ui(input(vec![key(egui::Key::Space, true)]), |ui| {
                show_list(ui, &state, false, &mut Launcher::new());
                assert!(!filters_open(&context));
                assert!(matches!(
                    crate::review_shortcut(ui, false, false, false),
                    Some(crate::Action::Playback(crate::Playback::Toggle))
                ));
            })
            .drop_without_applying_deltas();
    }

    #[test]
    fn active_filters_are_visible_and_can_be_cleared_at_both_widths() {
        let state = Snapshot {
            page: Page::Review,
            sort: Sort::Newest,
            scanning: true,
            found: 10_000,
            problems: 100,
            error: Some("A very long path in an error message/".repeat(90)),
            filters: ReviewFilters::parse(None, "1", "5", true).unwrap(),
            ..Snapshot::default()
        };
        for size in [vec2(430.0, 360.0), vec2(900.0, 680.0)] {
            let command = click_widgets(size, &["Filters active", "Clear filters"], |ui| {
                let (preview, command) = show_list(ui, &state, false, &mut Launcher::new());
                let preview = preview.unwrap();
                assert!(ui.max_rect().contains_rect(preview));
                assert!(preview.height() >= 230.0, "Review bounds are {preview:?}");
                command
            });
            assert!(matches!(
                command,
                Some(Command::Filter(filters)) if filters == ReviewFilters::default()
            ));
        }
    }

    #[test]
    fn quick_requests_keep_the_toolbar_steady_without_brightening_unavailable_actions() {
        let context = egui::Context::default();
        let state = Snapshot {
            page: Page::Kept,
            has_more: true,
            ..Snapshot::default()
        };
        let toolbar = |time, busy| {
            let input = egui::RawInput {
                time: Some(time),
                ..Default::default()
            };
            let frame = context.run_ui(input, |ui| {
                show_list(ui, &state, busy, &mut Launcher::new());
            });
            let labels = ["Review", "Refresh", "List", "Grid", "Export paths…"].map(|label| {
                frame
                    .shapes
                    .iter()
                    .find_map(|paint| match &paint.shape {
                        egui::Shape::Text(text) if text.galley.text() == label => Some((
                            text.pos,
                            text.override_text_color.unwrap_or(text.fallback_color).a(),
                        )),
                        _ => None,
                    })
                    .unwrap_or_else(|| panic!("Missing {label}"))
            });
            frame.drop_without_applying_deltas();
            labels
        };
        let ready = toolbar(0.0, false);
        assert_eq!(toolbar(0.1, true), ready);
        assert_eq!(toolbar(0.2, true), ready);
        let waiting = toolbar(0.3, true);
        assert!(waiting[0].1 < ready[0].1);
        assert_eq!(waiting[4], ready[4]);
        assert_eq!(toolbar(0.4, false), ready);
        assert!(click(&state, true, "Grid").is_none());
    }

    #[test]
    fn busy_refresh_cannot_issue_a_command() {
        assert!(click(&Snapshot::default(), true, "Refresh").is_none());
    }

    #[test]
    fn pause_and_resume_duplicate_detection_are_available_in_folders() {
        let mut state = Snapshot::default();
        assert!(matches!(
            click(&state, false, "Pause"),
            Some(Command::HashPause(true))
        ));
        state.hashing.paused = true;
        assert!(matches!(
            click(&state, false, "Resume"),
            Some(Command::HashPause(false))
        ));
    }

    #[test]
    fn duplicate_export_offers_all_paths_or_one_of_two_omission_rules() {
        for (label, mode) in [
            ("All duplicate paths", DuplicateExport::All),
            (
                "Omit the first path in natural order",
                DuplicateExport::OmitFirst,
            ),
            ("Omit the shallowest path", DuplicateExport::OmitShallowest),
        ] {
            let choice = click_widgets(vec2(430.0, 360.0), &["Export duplicates…", label], |ui| {
                duplicate_export_menu(ui, true)
            });
            assert_eq!(choice, Some(mode));
        }
    }

    #[test]
    fn folders_show_large_hash_progress_and_offer_all_speeds() {
        let mut state = Snapshot::default();
        assert!(matches!(
            click(&state, false, "Fast"),
            Some(Command::HashSpeed(HashSpeed::Fast))
        ));
        state.hashing.speed = HashSpeed::Fast;
        state.hashing.file_bytes = Some((51_000_000, 2_000_000_000));
        let (frame, _) = draw(&egui::Context::default(), &state, Vec::new());
        assert!(has_text(&frame, "Current file · 51.0 MB of 2.0 GB"));
        assert!(has_text(&frame, "Up to 80 MiB/s"));
        frame.drop_without_applying_deltas();
        assert!(matches!(
            click(&state, false, "Maximum"),
            Some(Command::HashSpeed(HashSpeed::Maximum))
        ));
        state.hashing.speed = HashSpeed::Maximum;
        let (frame, _) = draw(&egui::Context::default(), &state, Vec::new());
        assert!(has_text(&frame, "Uncapped"));
        frame.drop_without_applying_deltas();
        assert!(matches!(
            click(&state, false, "Background"),
            Some(Command::HashSpeed(HashSpeed::Background))
        ));
    }

    #[test]
    fn live_hash_speed_and_eta_fit_without_moving_file_progress() {
        let context = egui::Context::default();
        crate::desktop::configure(&context);
        let mut state = Snapshot::default();
        state.hashing.active = true;
        state.hashing.speed = HashSpeed::Fast;
        state.hashing.total = 1;
        state.hashing.total_bytes = 2_000_000_000;
        state.hashing.file_bytes = Some((51_000_000, state.hashing.total_bytes));
        let mut initial = None;
        for (rate, eta, expected) in [
            (None, None, "Measuring speed…"),
            (Some(12_300_000), None, "12.3 MB/s"),
            (
                Some(12_300_000),
                Some(Duration::from_secs(11_641)),
                "12.3 MB/s · ETA ≈ 3 h 15 min",
            ),
        ] {
            state.hashing.bytes_per_second = rate;
            state.hashing.eta = eta;
            let frame = context.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(430.0, 760.0))),
                    ..Default::default()
                },
                |ui| {
                    show_list(ui, &state, false, &mut Launcher::new());
                },
            );
            let limit = has_text(&frame, "Up to 80 MiB/s");
            let mut fits = false;
            let mut current = None;
            for shape in &frame.shapes {
                if let egui::Shape::Text(text) = &shape.shape {
                    let rect = Rect::from_min_size(text.pos, text.galley.size());
                    if text.galley.text() == expected {
                        fits = text.galley.rows.len() == 1 && shape.clip_rect.contains_rect(rect);
                    }
                    if text.galley.text() == "Current file · 51.0 MB of 2.0 GB" {
                        current = Some(rect);
                    }
                }
            }
            frame.drop_without_applying_deltas();
            assert!(limit);
            assert!(fits, "{expected}");
            let current = current.expect("Current file progress should be visible");
            assert_eq!(current, *initial.get_or_insert(current));
        }
    }

    #[test]
    fn hash_estimates_round_up_without_showing_zero_or_sixty_minutes() {
        for (seconds, expected) in [(1, "1 s"), (61, "2 min"), (3599, "1 h")] {
            assert_eq!(
                hash_rate_label(32_000, Some(Duration::from_secs(seconds))),
                format!("< 0.1 MB/s · ETA ≈ {expected}")
            );
        }
    }

    #[test]
    fn overall_hash_progress_includes_only_the_live_read_until_verified() {
        let mut state = Snapshot::default();
        state.hashing.total = 2;
        state.hashing.completed = 1;
        state.hashing.completed_bytes = 100_000_000;
        state.hashing.total_bytes = 300_000_000;
        for (live, label) in [
            (
                Some((50_000_000, 200_000_000)),
                "150.0 MB of 300.0 MB · 50%",
            ),
            (None, "100.0 MB of 300.0 MB · 33%"),
            (
                Some((200_000_000, 200_000_000)),
                "300.0 MB of 300.0 MB · 99%",
            ),
        ] {
            state.hashing.file_bytes = live;
            let (frame, _) = draw(&egui::Context::default(), &state, Vec::new());
            let shown = has_text(&frame, label);
            frame.drop_without_applying_deltas();
            assert!(shown, "{label}");
        }
        state.hashing.completed = 2;
        state.hashing.file_bytes = None;
        state.hashing.completed_bytes = state.hashing.total_bytes;
        let (frame, _) = draw(&egui::Context::default(), &state, Vec::new());
        let shown = has_text(&frame, "300.0 MB of 300.0 MB · 100%");
        frame.drop_without_applying_deltas();
        assert!(shown);
    }

    #[test]
    fn folders_show_the_trash_estimate_even_if_the_library_is_empty() {
        let state = Snapshot {
            trashed_bytes: Some(1_200_000),
            ..Snapshot::default()
        };
        let (frame, _) = draw(&egui::Context::default(), &state, Vec::new());
        assert!(has_text(&frame, "Moved to Trash over time · ≈ 1.2 MB"));
        frame.drop_without_applying_deltas();
    }

    #[test]
    fn library_progress_includes_skips_in_the_remainder_and_never_rounds_up_to_done() {
        for (total, treated, skipped, expected) in [
            (100, 50, 15, "50 of 100 left · 15 skipped · 50% treated"),
            (500, 499, 0, "1 of 500 left · 0 skipped · 99% treated"),
            (1, 1, 0, "0 of 1 left · 0 skipped · 100% treated"),
            (0, 0, 0, ""),
        ] {
            let state = Snapshot {
                library_progress: Some(crate::catalog::LibraryProgress {
                    total_bytes: total * 1_000_000,
                    remaining_bytes: (total - treated) * 1_000_000,
                    total,
                    treated,
                    skipped,
                }),
                ..Snapshot::default()
            };
            let (frame, _) = draw(&egui::Context::default(), &state, Vec::new());
            let heading = has_text(&frame, "Library progress");
            let sizes = has_text(&frame, "50.0 MB left of 100.0 MB total");
            let shown = has_text(&frame, expected);
            frame.drop_without_applying_deltas();
            assert_eq!(heading, total > 0);
            assert_eq!(sizes, total == 100);
            assert!(total == 0 || shown, "{expected}");
        }
    }

    #[test]
    fn folders_show_known_duplicate_totals_and_the_latest_scan_estimate() {
        let state = Snapshot {
            duplicate_totals: Some(crate::catalog::DuplicateTotals {
                extra_files: 3,
                duplicated: 2_500_000,
                recoverable: 1_200_000,
            }),
            ..Snapshot::default()
        };
        // Fit all the rows in the scroll area so egui paints the totals.
        let frame = egui::Context::default().run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(430.0, 680.0))),
                ..Default::default()
            },
            |ui| {
                assert!(
                    show_list(ui, &state, false, &mut Launcher::new())
                        .1
                        .is_none()
                );
            },
        );
        assert!(has_text(
            &frame,
            "Includes known files in unchecked folders."
        ));
        assert!(has_text(&frame, "3 extra files · 2.5 MB duplicated"));
        assert!(has_text(
            &frame,
            "≈ 1.2 MB recoverable · Available files in checked folders, last scan"
        ));
        frame.drop_without_applying_deltas();
    }

    #[test]
    fn an_outstanding_command_disables_pause() {
        assert!(click(&Snapshot::default(), true, "Pause").is_none());
    }

    #[test]
    fn folders_explain_portable_trash_only_for_known_drives() {
        for (volume, status) in [
            ("macos:portable", "Online · Trash verifies file contents"),
            ("unverified:1:mount", "No drive ID · Trash unavailable"),
        ] {
            let source = Source {
                id: 1,
                path: "Photos".into(),
                volume: volume.into(),
                object: None,
                relative: "Photos".into(),
                exclude: false,
                enabled: true,
            };
            let state = Snapshot {
                sources: vec![(source, Some(Status::Uncertain))],
                ..Snapshot::default()
            };
            let (frame, _) = draw(&egui::Context::default(), &state, Vec::new());
            assert!(has_text(&frame, status));
            frame.drop_without_applying_deltas();
        }
    }

    #[test]
    fn folder_checkbox_targets_the_saved_rule() {
        let state = Snapshot {
            sources: vec![(
                Source {
                    id: 42,
                    path: "Camera roll".into(),
                    volume: "volume".into(),
                    object: None,
                    relative: "Camera roll".into(),
                    exclude: false,
                    enabled: true,
                },
                Some(Status::Online),
            )],
            ..Snapshot::default()
        };
        assert!(matches!(
            click(&state, false, "Camera roll"),
            Some(Command::Toggle(42, false))
        ));
    }

    #[test]
    fn every_saved_tab_can_change_the_shared_view() {
        for page in [Page::Kept, Page::Skipped, Page::Rejected] {
            let mut state = Snapshot {
                page,
                ..Snapshot::default()
            };
            assert!(matches!(
                click(&state, false, "Grid"),
                Some(Command::GridView(true))
            ));
            state.grid_view = true;
            assert!(matches!(
                click(&state, false, "List"),
                Some(Command::GridView(false))
            ));
            assert!(click(&state, false, "Grid").is_none());
        }
    }

    #[test]
    fn saved_tabs_and_inspection_load_more_without_paging_buttons() {
        for (page, inspection) in [
            (Page::Kept, None),
            (Page::Skipped, None),
            (Page::Rejected, None),
            (Page::Rejected, Some(ready(1))),
        ] {
            let mut state = if page == Page::Rejected {
                rejected_selection()
            } else {
                kept_selection_fixture()
            };
            state.page = page;
            state.inspection = inspection;
            state.has_more = true;
            state.rows[0].available = false;
            for grid in [false, true] {
                state.grid_view = grid;
                let context = egui::Context::default();
                let (frame, command) = draw(&context, &state, vec![]);
                let buttons = has_text(&frame, "Previous") || has_text(&frame, "Next");
                frame.drop_without_applying_deltas();
                assert!(!buttons);
                assert!(
                    matches!(command, Some(Command::SavedWindow(range)) if range.start == 0 && range.end > 1)
                );
                let frame = context.run_ui(input(vec![]), |ui| {
                    assert!(
                        show_list(ui, &state, true, &mut Launcher::new())
                            .1
                            .is_none()
                    );
                });
                frame.drop_without_applying_deltas();
            }
        }
    }

    #[test]
    fn continuous_scroll_preserves_visible_files_across_forward_and_backward_loads() {
        for grid in [false, true] {
            let mut state = kept_selection_fixture();
            let template = state.rows.pop().unwrap();
            let rows: Vec<_> = (0..121)
                .map(|id| {
                    let mut row = template.clone();
                    row.token.id = id;
                    let folder = if id < 7 { "First" } else { "Second" };
                    row.file.path = format!("Photos/{folder}/file{id}.jpg").into();
                    row
                })
                .collect();
            state.grid_view = grid;
            state.rows = rows[..PAGE_SIZE].to_vec();
            state.has_more = true;
            let context = egui::Context::default();
            let frame = |state: &Snapshot, delta: f32| {
                let mut command = None;
                let input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(720.0, 620.0))),
                    events: vec![
                        egui::Event::PointerMoved(egui::pos2(350.0, 380.0)),
                        egui::Event::MouseWheel {
                            unit: egui::MouseWheelUnit::Point,
                            delta: vec2(0.0, delta),
                            // Start a trackpad gesture so wheel smoothing
                            // cannot move the view during the comparison.
                            phase: if delta == 0.0 {
                                egui::TouchPhase::Start
                            } else {
                                egui::TouchPhase::Move
                            },
                            source: egui::MouseWheelSource::Trackpad,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                    ..Default::default()
                };
                let output = context.run_ui(input, |ui| {
                    command = show_list(ui, state, false, &mut Launcher::new()).1;
                });
                let visible = output
                    .shapes
                    .iter()
                    .filter_map(|paint| match &paint.shape {
                        egui::Shape::Text(text)
                            if text.galley.text().contains("file")
                                && text.galley.text().contains(".jpg")
                                && paint.clip_rect.contains(text.pos) =>
                        {
                            Some((text.galley.text().to_owned(), text.pos))
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                output.drop_without_applying_deltas();
                (visible, command)
            };
            frame(&state, 0.0);
            for direction in [-1.0, 1.0] {
                let mut reached_end = false;
                for _ in 0..60 {
                    let (_, command) = frame(&state, direction * 360.0);
                    if let Some(Command::SavedWindow(range)) = command {
                        let before = frame(&state, 0.0).0;
                        assert_ne!(before, []);
                        assert!(range.len() < rows.len());
                        state.offset = range.start;
                        state.has_more = range.end < rows.len();
                        state.rows = rows[range.start..range.end.min(rows.len())].to_vec();
                        let (after, _) = frame(&state, 0.0);
                        // Egui rounds the scroll origin to whole pixels.
                        assert_eq!(before.len(), after.len());
                        for ((file, position), (name, current)) in before.iter().zip(&after) {
                            assert_eq!(file, name);
                            assert!(
                                position.distance(*current) <= 1.0,
                                "{file}: {position:?} -> {current:?}"
                            );
                        }
                    }
                    if (direction < 0.0 && !state.has_more)
                        || (direction > 0.0 && state.offset == 0)
                    {
                        reached_end = true;
                        break;
                    }
                }
                assert!(reached_end, "grid {grid}, direction {direction}");
            }
        }
    }

    #[test]
    fn saved_tabs_offer_path_export_in_both_layouts() {
        for page in [Page::Kept, Page::Skipped, Page::Rejected] {
            for grid_view in [true, false] {
                let state = Snapshot {
                    page,
                    grid_view,
                    ..Snapshot::default()
                };
                let (frame, _) = draw(&egui::Context::default(), &state, Vec::new());
                let shown = has_text(&frame, "Export paths…");
                frame.drop_without_applying_deltas();
                assert!(shown, "{page:?} grid {grid_view}");
            }
        }
    }

    #[test]
    fn saved_size_spans_pages_and_layouts() {
        for page in [Page::Kept, Page::Skipped, Page::Rejected] {
            for grid_view in [false, true] {
                let state = Snapshot {
                    page,
                    grid_view,
                    saved_bytes: 12_345_678_900,
                    offset: PAGE_SIZE,
                    has_more: true,
                    ..Snapshot::default()
                };
                let (frame, _) = draw(&egui::Context::default(), &state, Vec::new());
                let shown = has_text(&frame, "12.3 GB total");
                frame.drop_without_applying_deltas();
                assert!(shown, "{page:?} grid {grid_view}");
            }
        }
    }

    #[test]
    fn saved_pages_show_each_drive_and_immediate_parent_above_their_files() {
        let mut state = kept_selection_fixture();
        let first = state.rows.pop().unwrap();
        state.offset = PAGE_SIZE;
        // The page can start inside a folder, and two drives can
        // have used the same mount point at different times.
        for (id, volume, relative) in [
            (1, "disk:123456789", "Trip/a.jpg"),
            (2, "disk:123456789", "Trip/b.jpg"),
            (3, "disk:123456789", "Trip/Day/c.jpg"),
            (4, "disk:abcdefghi", "Trip/Day/d.jpg"),
        ] {
            let mut row = first.clone();
            row.token.id = id;
            row.file.volume = volume.into();
            row.file.relative = relative.into();
            row.file.path = format!("Media/{relative}").into();
            state.rows.push(row);
        }
        for page in [Page::Kept, Page::Skipped] {
            state.page = page;
            for grid in [false, true] {
                state.grid_view = grid;
                let frame = egui::Context::default().run_ui(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(
                            egui::Pos2::ZERO,
                            vec2(900.0, 1200.0),
                        )),
                        ..Default::default()
                    },
                    |ui| {
                        show_list(ui, &state, false, &mut Launcher::new());
                    },
                );
                let mut labels = Vec::new();
                for shape in &frame.shapes {
                    if let egui::Shape::Text(text) = &shape.shape {
                        let label = text.galley.text();
                        if label.starts_with("Drive ")
                            || label.starts_with("Media/")
                            || matches!(label, "a.jpg" | "b.jpg" | "c.jpg" | "d.jpg")
                        {
                            labels.push(label.to_owned());
                        }
                    }
                }
                frame.drop_without_applying_deltas();
                assert_eq!(
                    labels,
                    [
                        "Drive Media · 12345678",
                        "Media/Trip",
                        if grid { "a.jpg" } else { "Media/Trip/a.jpg" },
                        if grid { "b.jpg" } else { "Media/Trip/b.jpg" },
                        "Media/Trip/Day",
                        if grid {
                            "c.jpg"
                        } else {
                            "Media/Trip/Day/c.jpg"
                        },
                        "Drive Media · abcdefgh",
                        "Media/Trip/Day",
                        if grid {
                            "d.jpg"
                        } else {
                            "Media/Trip/Day/d.jpg"
                        },
                    ],
                    "{page:?} grid {grid}"
                );
            }
        }
    }

    #[test]
    fn deleted_headings_keep_totals_when_the_mount_is_unknown() {
        let mut state = rejected_selection();
        let file = &mut state.rows[0].file;
        file.volume = "linux:external".into();
        file.path = "Share/photo.jpg".into();
        file.relative = "Albums/Share/photo.jpg".into();
        let (frame, _) = draw(&egui::Context::default(), &state, Vec::new());
        let drive = has_text(&frame, "Drive linux:external  ·  1 file · 42 B");
        let folder = has_text(&frame, "Share  ·  1 file · 42 B");
        frame.drop_without_applying_deltas();
        assert!(drive && folder);
    }

    #[test]
    fn deleted_grid_clicks_target_the_tile_or_its_folder() {
        let mut state = rejected_selection();
        state.grid_view = true;
        let row = &state.rows[0];
        let path = &row.file.path;
        let folder = path.parent().unwrap();
        for (label, file) in [
            (format!("Select file {}", path.display()), true),
            (format!("Select folder {}", folder.display()), false),
        ] {
            let mut grid = Grid::default();
            let command = click_widgets(vec2(900.0, 680.0), &[&label], |ui| {
                show(ui, &state, false, &mut Launcher::new(), &mut grid).1
            });
            match command {
                Some(Command::SelectOnly(Page::Rejected, token, selected)) if file => {
                    assert_eq!((token, &selected), (row.token, path));
                }
                Some(Command::Select(Selection::Folder(token, selected), false)) if !file => {
                    assert_eq!((token, &selected), (row.token, path));
                }
                _ => panic!("Wrong target for {label}"),
            }
        }
    }

    #[test]
    fn skipped_grid_returns_the_chosen_path_to_review() {
        let dir = Fixture::new();
        let path = dir.0.join("deferred.jpg");
        fs::write(&path, []).unwrap();
        let mut catalog = Catalog::open(&dir.database()).unwrap();
        catalog.add(std::slice::from_ref(&dir.0), false).unwrap();
        catalog.merge(&[Observation::read(&path).unwrap()]).unwrap();
        let token = catalog.current(1).unwrap().unwrap();
        catalog.decide(token, Decision::Skip).unwrap();
        let state = Snapshot {
            grid_view: true,
            page: Page::Skipped,
            rows: catalog.saved(Decision::Skip, 0, PAGE_SIZE).unwrap(),
            ..Snapshot::default()
        };
        let mut grid = Grid::default();
        let reset = format!("Unskip {}", path.display());
        let label = format!("Select file {}", path.display());
        for grid_view in [false, true] {
            let state = Snapshot {
                grid_view,
                saved_selected: 1,
                ..state.clone()
            };
            match click(&state, false, &label) {
                Some(Command::Saved(SavedAction::File(target, saved, true))) if !grid_view => {
                    assert_eq!((target, &saved), (state.rows[0].token, &path));
                }
                Some(Command::SelectOnly(Page::Skipped, target, saved)) if grid_view => {
                    assert_eq!((target, &saved), (state.rows[0].token, &path));
                }
                _ => panic!("Wrong selection for {label}"),
            }
            assert!(matches!(
                click(&state, false, "Unskip selected"),
                Some(Command::Saved(SavedAction::ReturnSelected))
            ));
        }
        let menu = format!("File actions for {}", path.display());
        let command = click_widgets(vec2(430.0, 360.0), &[&menu, &reset], |ui| {
            show(ui, &state, false, &mut Launcher::new(), &mut grid).1
        });
        assert!(matches!(command, Some(Command::Reset(target, saved))
            if target == state.rows[0].token && saved == path));
    }

    #[test]
    fn grid_modifier_click_toggles_the_tile_in_each_saved_tab() {
        for page in [Page::Kept, Page::Skipped, Page::Rejected] {
            let mut state = if page == Page::Rejected {
                rejected_selection()
            } else {
                kept_selection_fixture()
            };
            state.page = page;
            state.grid_view = true;
            let row = &state.rows[0];
            let context = egui::Context::default();
            let command = grid_click(
                &context,
                &state,
                egui::PointerButton::Primary,
                egui::Modifiers::COMMAND,
            );
            match command {
                Some(Command::Select(Selection::File(token, path), selected))
                    if page == Page::Rejected =>
                {
                    assert_eq!(
                        (token, &path, selected),
                        (row.token, &row.file.path, !row.selected)
                    );
                }
                Some(Command::Saved(SavedAction::File(token, path, selected)))
                    if page != Page::Rejected =>
                {
                    assert_eq!(
                        (token, &path, selected),
                        (row.token, &row.file.path, !row.selected)
                    );
                }
                _ => panic!("Missing modifier click on {page:?}"),
            }
        }
    }

    #[test]
    fn grid_right_click_opens_the_file_menu_without_changing_selection() {
        let mut state = kept_selection_fixture();
        state.grid_view = true;
        let context = egui::Context::default();
        assert!(
            grid_click(
                &context,
                &state,
                egui::PointerButton::Secondary,
                egui::Modifiers::NONE
            )
            .is_none()
        );
        let (frame, command) = draw(&context, &state, vec![]);
        let name = format!("Return {} to review", state.rows[0].file.path.display());
        let reset = node(&frame, &name);
        frame.drop_without_applying_deltas();
        assert!(command.is_none());
        let (frame, command) = draw(&context, &state, vec![access(Action::Click, reset)]);
        frame.drop_without_applying_deltas();
        assert!(matches!(command, Some(Command::Reset(token, path))
            if token == state.rows[0].token && path == state.rows[0].file.path));
    }

    fn grid_click(
        context: &egui::Context,
        state: &Snapshot,
        button: egui::PointerButton,
        modifiers: egui::Modifiers,
    ) -> Option<Command> {
        context.enable_accesskit();
        let size = vec2(900.0, 680.0);
        let mut grid = Grid::default();
        let mut command = None;
        let mut render = |events| {
            context.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, size)),
                    events,
                    ..Default::default()
                },
                |ui| {
                    if let Some(result) = show(ui, state, false, &mut Launcher::new(), &mut grid).1
                    {
                        assert!(command.replace(result).is_none());
                    }
                },
            )
        };
        let frame = render(Vec::new());
        let label = format!("Select file {}", state.rows[0].file.path.display());
        let bounds = frame
            .platform_output
            .accesskit_update
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .find(|(_, n)| n.label() == Some(&label))
            .unwrap()
            .1
            .bounds()
            .unwrap();
        frame.drop_without_applying_deltas();
        #[expect(clippy::cast_possible_truncation)]
        let pos = egui::pos2(bounds.x0 as f32 + 40.0, bounds.y0 as f32 + 45.0);
        for pressed in [true, false] {
            render(vec![
                egui::Event::ModifiersChanged(modifiers),
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    modifiers,
                },
            ])
            .drop_without_applying_deltas();
        }
        command
    }

    #[test]
    fn grid_limits_long_names_to_two_lines_without_inline_actions() {
        let mut state = kept_selection_fixture();
        state.grid_view = true;
        let name = "Long filename of a video from a vacation ".repeat(5) + ".mp4";
        state.rows[0].file.path.set_file_name(&name);
        for width in [185.0, 205.0, 280.0, 360.0] {
            let frame = egui::Context::default().run_ui(egui::RawInput::default(), |ui| {
                ui.set_width(width);
                saved_row(
                    ui,
                    &state.rows[0],
                    &state,
                    false,
                    &mut Launcher::new(),
                    Some(&mut Grid::default()),
                    &mut None,
                );
            });
            let filename = frame.shapes.iter().find_map(|s| match &s.shape {
                egui::Shape::Text(text) if text.galley.text() == name => Some((
                    text.galley.rows.len(),
                    text.galley.elided,
                    text.galley.size().x,
                )),
                _ => None,
            });
            let actions =
                has_text(&frame, "Return to review") || has_text(&frame, "Select folder…");
            frame.drop_without_applying_deltas();
            assert!(
                matches!(filename, Some((2, true, w)) if w <= width),
                "{filename:?}"
            );
            assert!(!actions);
        }
    }

    #[test]
    fn grid_distinguishes_identical_filenames_by_full_path_in_the_menu() {
        let dir = Fixture::new();
        let mut catalog = Catalog::open(&dir.database()).unwrap();
        catalog.add(std::slice::from_ref(&dir.0), false).unwrap();
        for folder in ["Trip", "tmp"] {
            let path = dir.0.join(folder).join("A.jpg");
            fs::create_dir(path.parent().unwrap()).unwrap();
            fs::write(&path, []).unwrap();
            catalog.merge(&[Observation::read(&path).unwrap()]).unwrap();
            let token = catalog
                .next_candidate(Sort::Path, None, false)
                .unwrap()
                .unwrap();
            catalog.decide(token, Decision::Keep).unwrap();
        }
        // Unavailable files still need their paths and reset actions.
        catalog.begin_scan().unwrap();
        let state = Snapshot {
            grid_view: true,
            page: Page::Kept,
            rows: catalog.saved(Decision::Keep, 0, PAGE_SIZE).unwrap(),
            ..Snapshot::default()
        };
        let row = &state.rows[1];
        for size in [vec2(430.0, 360.0), vec2(900.0, 680.0)] {
            let mut grid = Grid::default();
            let reset = format!("Return {} to review", row.file.path.display());
            let menu = format!("File actions for {}", row.file.path.display());
            let command = click_widgets(size, &[&menu, &reset], |ui| {
                show(ui, &state, false, &mut Launcher::new(), &mut grid).1
            });
            assert!(
                matches!(command, Some(Command::Reset(token, path)) if token==row.token && path==row.file.path)
            );
            // Each folder starts a grid row. Paint both rows at the
            // tested width, including the second path below the fold.
            let frame = egui::Context::default().run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(size.x, 960.0))),
                    ..Default::default()
                },
                |ui| {
                    show(ui, &state, false, &mut Launcher::new(), &mut grid);
                },
            );
            let paths = state.rows.iter().all(|row| {
                has_text(&frame, row.file.path.parent().unwrap().to_str().unwrap())
                    && !has_text(&frame, row.file.path.to_str().unwrap())
            }) && has_text(&frame, "A.jpg");
            let unavailable = has_text(&frame, "Unavailable");
            frame.drop_without_applying_deltas();
            assert!(paths && unavailable);
        }
    }

    #[test]
    fn saved_file_actions_target_the_clicked_row() {
        let fixture = Fixture::new();
        let mut catalog = Catalog::open(&fixture.database()).unwrap();
        catalog
            .add(std::slice::from_ref(&fixture.0), false)
            .unwrap();
        for name in ["Album.jpg", "Trip.jpg"] {
            let path = fixture.0.join(name);
            fs::write(&path, []).unwrap();
            catalog.merge(&[Observation::read(&path).unwrap()]).unwrap();
            let item = catalog
                .next_candidate(Sort::Path, None, false)
                .unwrap()
                .unwrap();
            catalog.decide(item, Decision::Keep).unwrap();
        }
        let state = Snapshot {
            page: Page::Kept,
            rows: catalog.saved(Decision::Keep, 0, PAGE_SIZE).unwrap(),
            ..Snapshot::default()
        };
        for grid_view in [false, true] {
            let state = Snapshot {
                grid_view,
                ..state.clone()
            };
            let second = &state.rows[1];
            let menu = format!("File actions for {}", second.file.path.display());
            for action in [crate::FileAction::Open, crate::FileAction::Reveal] {
                let mut launcher = Launcher::new();
                let command = click_widgets(vec2(430.0, 360.0), &[&menu, action.label()], |ui| {
                    show_list(ui, &state, false, &mut launcher).1
                });
                assert!(matches!(command,
                    Some(Command::External { page: Page::Kept, token, request })
                    if token == second.token && request.path == second.file.path
                ));
            }
        }
    }

    #[test]
    fn kept_list_checkboxes_target_the_saved_revision() {
        let mut state = kept_selection_fixture();
        for selected in [false, true] {
            state.rows[0].selected = selected;
            let row = &state.rows[0];
            let label = format!("Select file {}", row.file.path.display());
            assert!(matches!(
                click(&state, false, &label),
                Some(Command::Saved(SavedAction::File(token, path, next)))
                    if token == row.token && path == row.file.path && next != selected
            ));
        }
    }

    #[test]
    fn kept_folder_menu_stops_at_the_outer_same_volume_root() {
        let mut state = kept_selection_fixture();
        let row = &state.rows[0];
        let parent = row.file.path.parent().unwrap();
        let root = parent.parent().unwrap();
        let above_root = root.parent().unwrap();
        state.sources = [
            (parent, row.file.volume.as_str(), true, false),
            (root, row.file.volume.as_str(), false, false),
            (above_root, row.file.volume.as_str(), true, true),
            (above_root, "Different volume", true, false),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, (path, volume, enabled, exclude))| {
            (
                Source {
                    id: i64::try_from(index).unwrap(),
                    path: path.to_owned(),
                    volume: volume.to_owned(),
                    relative: PathBuf::new(),
                    object: None,
                    enabled,
                    exclude,
                },
                None,
            )
        })
        .collect();

        let context = egui::Context::default();
        context.enable_accesskit();
        let (frame, _) = draw(&context, &state, Vec::new());
        let trigger = node(
            &frame,
            &format!("Select folder for {}", row.file.path.display()),
        );
        frame.drop_without_applying_deltas();
        let (frame, command) = draw(&context, &state, vec![access(Action::Click, trigger)]);
        assert!(command.is_none());
        frame.drop_without_applying_deltas();
        let (frame, _) = draw(&context, &state, Vec::new());
        assert!(has_text(&frame, "Includes files in subfolders."));
        assert!(has_text(&frame, parent.to_str().unwrap()));
        assert!(!has_text(&frame, above_root.to_str().unwrap()));
        let folder = node(&frame, root.to_str().unwrap());
        frame.drop_without_applying_deltas();
        let (frame, command) = draw(&context, &state, vec![access(Action::Click, folder)]);
        assert!(matches!(
            command,
            Some(Command::Saved(SavedAction::Folder(token, path, folder)))
                if token == row.token && path == row.file.path && folder.as_path() == root
        ));
        frame.drop_without_applying_deltas();
    }

    #[test]
    fn kept_bulk_controls_use_the_selection_count_and_wait_for_scans() {
        let mut state = kept_selection_fixture();
        state.saved_selected = 3;
        let (frame, _) = draw(&egui::Context::default(), &state, Vec::new());
        assert!(has_text(&frame, "3 selected"));
        frame.drop_without_applying_deltas();
        assert!(matches!(
            click(&state, false, "Clear"),
            Some(Command::Saved(SavedAction::Clear))
        ));
        assert!(matches!(
            click(&state, false, "Return selected to review"),
            Some(Command::Saved(SavedAction::ReturnSelected))
        ));
        assert!(click(&state, true, "Return selected to review").is_none());
        state.scanning = true;
        assert!(click(&state, false, "Clear").is_none());
        assert!(click(&state, false, "Return selected to review").is_none());
        let label = format!("Select file {}", state.rows[0].file.path.display());
        assert!(click(&state, false, &label).is_none());
    }

    #[test]
    fn returning_an_unavailable_rejection_targets_its_saved_revision() {
        let fixture = Fixture::new();
        let path = fixture.0.join("Camera roll.mp4");
        fs::write(&path, []).unwrap();
        let mut catalog = Catalog::open(&fixture.database()).unwrap();
        catalog
            .add(std::slice::from_ref(&fixture.0), false)
            .unwrap();
        catalog.merge(&[Observation::read(&path).unwrap()]).unwrap();
        let item = catalog
            .next_candidate(Sort::Largest, None, false)
            .unwrap()
            .unwrap();
        catalog.decide(item, Decision::Delete).unwrap();
        catalog.begin_scan().unwrap();
        let state = Snapshot {
            page: Page::Rejected,
            rows: catalog.saved(Decision::Delete, 0, PAGE_SIZE).unwrap(),
            ..Snapshot::default()
        };
        let target = state.rows[0].token;
        let context = egui::Context::default();
        context.enable_accesskit();
        let frame = context.run_ui(input(Vec::new()), |ui| {
            show_list(ui, &state, false, &mut Launcher::new());
        });
        let tree = frame.platform_output.accesskit_update.as_ref().unwrap();
        assert!(!tree.nodes.iter().any(|(_, node)| {
            node.label()
                .is_some_and(|label| label.starts_with("File actions"))
        }));
        frame.drop_without_applying_deltas();
        assert!(matches!(
            click(&state, false, &format!("Unmark {}", path.display())),
            Some(Command::Reset(token, saved)) if token == target && saved == path
        ));
    }

    #[test]
    fn rejection_checkboxes_identify_the_file_and_its_folder_at_both_widths() {
        let state = rejected_selection();
        let row = &state.rows[0];
        let file = format!("Select file {}", row.file.path.display());
        let folder = format!(
            "Select folder {}",
            row.file.path.parent().unwrap().display()
        );
        for size in [vec2(430.0, 360.0), vec2(900.0, 680.0)] {
            let mut launcher = Launcher::new();
            let mut click = |name: &str| {
                click_widgets(size, &[name], |ui| {
                    show_list(ui, &state, false, &mut launcher).1
                })
            };
            assert!(
                matches!(click(&file), Some(Command::Select(Selection::File(token, path), false))
                if token == row.token && path == row.file.path)
            );
            assert!(
                matches!(click(&folder), Some(Command::Select(Selection::Folder(token, path), false))
                if token == row.token && path == row.file.path)
            );
            assert!(matches!(click("Inspect selection"), Some(Command::Inspect)));
            assert!(matches!(
                click("Clear"),
                Some(Command::Select(Selection::All, false))
            ));
        }
    }

    #[test]
    fn mixed_deleted_selection_only_allows_unmarking() {
        let mut state = rejected_selection();
        state.selection.count = 2;
        state.selection.blocked = 1;
        state.selection.blocked_bytes = 12;
        for grid_view in [false, true] {
            state.grid_view = grid_view;
            assert!(matches!(
                click(&state, false, "Unmark selected"),
                Some(Command::UnmarkSelected)
            ));
            assert!(click(&state, false, "Inspect selection").is_none());
            if crate::trash::available() {
                assert!(click(&state, false, "Move to Trash…").is_none());
            }
            assert!(click(&state, true, "Unmark selected").is_none());
        }
    }

    #[test]
    fn inspection_returns_focus_to_refresh_when_every_file_was_left_out() {
        let mut state = rejected_selection();
        let context = egui::Context::default();
        context.enable_accesskit();
        state.selection.selected = 0;
        state.selection.eligible = 0;
        state.selection.selected_bytes = 0;
        state.inspection = Some(Inspection::Ready {
            id: 1,
            direct: false,
            warnings: crate::catalog::Warnings {
                all_selected: 0,
                unverified: 0,
                unhashed: 0,
                excluded: 1,
            },
        });
        if crate::trash::available() {
            assert!(click(&state, false, "Move to Trash…").is_none());
        }
        context
            .run_ui(input(Vec::new()), |ui| {
                show_list(ui, &state, false, &mut Launcher::new());
            })
            .drop_without_applying_deltas();
        state.inspection = None;
        let frame = context.run_ui(input(Vec::new()), |ui| {
            show_list(ui, &state, false, &mut Launcher::new());
        });
        let tree = frame.platform_output.accesskit_update.as_ref().unwrap();
        assert!(
            tree.nodes
                .iter()
                .any(|(id, node)| *id == tree.focus && node.label() == Some("Refresh"))
        );
        frame.drop_without_applying_deltas();
    }

    #[test]
    fn long_rejected_paths_wrap_before_the_action_column() {
        let mut state = rejected_selection();
        state.rows[0].file.path = PathBuf::from(format!("/Photos/{}/clip.mp4", "A".repeat(90)));
        let path = state.rows[0].file.path.display().to_string();
        for size in [vec2(430.0, 360.0), vec2(900.0, 680.0)] {
            let mut input = input(Vec::new());
            input.screen_rect = Some(Rect::from_min_size(egui::Pos2::ZERO, size));
            let frame = egui::Context::default().run_ui(input, |ui| {
                show_list(ui, &state, false, &mut Launcher::new());
            });
            let text = |label: &str| {
                frame
                    .shapes
                    .iter()
                    .find_map(|clipped| {
                        if let egui::Shape::Text(text) = &clipped.shape
                            && text.galley.text() == label
                        {
                            return Some(Rect::from_min_size(text.pos, text.galley.size()));
                        }
                        None
                    })
                    .unwrap_or_else(|| panic!("Missing {label}"))
            };
            let reset = text("Unmark");
            assert!(text(&path).right() < reset.left());
            assert!(reset.right() <= size.x);
            frame.drop_without_applying_deltas();
        }
    }

    #[test]
    fn inspection_shows_warnings_and_escape_returns_focus_to_the_selection() {
        let mut state = rejected_selection();
        let context = egui::Context::default();
        context.enable_accesskit();
        state.inspection = Some(ready(1));
        let frame = context.run_ui(input(vec![key(egui::Key::Escape, true)]), |ui| {
            let command = show_list(ui, &state, false, &mut Launcher::new()).1;
            assert!(matches!(command, Some(Command::CloseInspection)));
            assert!(!ui.input(|input| input.key_pressed(egui::Key::Escape)));
        });
        assert!(frame.shapes.iter().any(|clipped| matches!(&clipped.shape,
            egui::Shape::Text(text) if text.galley.text().contains("All known copies selected"))));
        frame.drop_without_applying_deltas();
        state.inspection = None;
        let frame = context.run_ui(input(Vec::new()), |ui| {
            show_list(ui, &state, false, &mut Launcher::new());
        });
        let tree = frame.platform_output.accesskit_update.as_ref().unwrap();
        assert!(
            tree.nodes
                .iter()
                .any(|(id, node)| *id == tree.focus && node.label() == Some("Inspect selection"))
        );
        frame.drop_without_applying_deltas();
    }

    #[test]
    fn trash_requires_separate_confirmation_for_the_ready_inspection() {
        let mut state = rejected_selection();
        state.inspection = Some(ready(37));
        if !crate::trash::available() {
            let (frame, command) = draw(&egui::Context::default(), &state, Vec::new());
            assert!(has_text(&frame, "System Trash is unavailable."));
            assert!(command.is_none());
            frame.drop_without_applying_deltas();
            return;
        }
        assert!(click(&state, false, "Move to Trash…").is_none());
        for size in [vec2(430.0, 360.0), vec2(900.0, 680.0)] {
            let mut launcher = Launcher::new();
            assert!(matches!(
                click_widgets(size, &["Move to Trash…", "Move to Trash"], |ui| {
                    show_list(ui, &state, false, &mut launcher).1
                }),
                Some(Command::MoveToTrash(37))
            ));
        }
    }

    #[test]
    fn direct_trash_starts_preflight_only_for_a_selection_on_supported_systems() {
        let mut state = rejected_selection();
        if !crate::trash::available() {
            let (frame, command) = draw(&egui::Context::default(), &state, Vec::new());
            assert!(!has_text(&frame, "Move to Trash…"));
            assert!(command.is_none());
            frame.drop_without_applying_deltas();
            return;
        }
        assert!(matches!(
            click(&state, false, "Move to Trash…"),
            Some(Command::PrepareTrash)
        ));
        state.selection.selected = 0;
        assert!(click(&state, false, "Move to Trash…").is_none());
    }

    #[test]
    fn direct_confirmation_blocks_navigation_and_fits_all_warnings() {
        if !crate::trash::available() {
            return;
        }
        let mut state = rejected_selection();
        let context = egui::Context::default();
        context.enable_accesskit();
        let (frame, _) = draw(&context, &state, Vec::new());
        let review = node(&frame, "Review");
        frame.drop_without_applying_deltas();

        state.inspection = Some(direct_ready(12));
        let (frame, command) = draw(
            &context,
            &state,
            vec![access(Action::Click, review), key(egui::Key::Enter, true)],
        );
        assert!(command.is_none());
        frame.drop_without_applying_deltas();
        let (frame, command) = draw(&context, &state, Vec::new());
        assert!(command.is_none());
        let tree = frame.platform_output.accesskit_update.as_ref().unwrap();
        assert_eq!(tree.focus, node(&frame, "Cancel"));
        let window = input(Vec::new()).screen_rect.unwrap();
        for label in [
            "Move 1 file to Trash?",
            "42 B",
            "All known copies selected in 1 duplicate group.",
            "No remaining copy verified as available in 2 duplicate groups.",
            "Awaiting fingerprints · 3",
            "Left out after verification · 4",
            "Move to Trash",
        ] {
            assert!(
                frame.shapes.iter().any(|clip| {
                    matches!(&clip.shape, egui::Shape::Text(text)
                    if text.galley.text() == label
                    && window.contains_rect(Rect::from_min_size(text.pos, text.galley.size())))
                }),
                "Missing or clipped: {label}"
            );
        }
        let confirm = node(&frame, "Move to Trash");
        frame.drop_without_applying_deltas();
        let (frame, command) = draw(&context, &state, vec![access(Action::Click, confirm)]);
        assert!(matches!(command, Some(Command::MoveToTrash(12))));
        frame.drop_without_applying_deltas();
    }

    #[test]
    fn direct_confirmation_cancel_and_escape_return_to_the_selection() {
        if !crate::trash::available() {
            return;
        }
        for escape in [false, true] {
            let mut state = rejected_selection();
            state.inspection = Some(direct_ready(1));
            let context = egui::Context::default();
            context.enable_accesskit();
            let (frame, command) = draw(&context, &state, Vec::new());
            assert!(command.is_none());
            frame.drop_without_applying_deltas();
            let (frame, _) = draw(&context, &state, Vec::new());
            let event = if escape {
                key(egui::Key::Escape, true)
            } else {
                access(Action::Click, node(&frame, "Cancel"))
            };
            frame.drop_without_applying_deltas();
            let (frame, command) = draw(&context, &state, vec![event]);
            assert!(matches!(command, Some(Command::CloseInspection)));
            frame.drop_without_applying_deltas();

            state.inspection = None;
            let (frame, command) = draw(&context, &state, Vec::new());
            assert!(command.is_none());
            let tree = frame.platform_output.accesskit_update.as_ref().unwrap();
            assert_eq!(tree.focus, node(&frame, "Move to Trash…"));
            frame.drop_without_applying_deltas();
        }
    }

    #[test]
    fn direct_preflight_with_no_verified_files_shows_the_issue_and_back() {
        let mut state = rejected_selection();
        state.inspection = Some(Inspection::Ready {
            id: 1,
            direct: true,
            warnings: crate::catalog::Warnings {
                all_selected: 0,
                unverified: 0,
                unhashed: 0,
                excluded: 1,
            },
        });
        state.selection.selected = 0;
        state.selection.selected_bytes = 0;
        state.rows[0].rejection.as_mut().unwrap().issue = Some("File unavailable".into());
        let (frame, command) = draw(&egui::Context::default(), &state, Vec::new());
        assert!(command.is_none());
        assert!(has_text(&frame, "File unavailable"));
        assert!(!has_text(&frame, "Move to Trash"));
        assert!(!has_text(&frame, "Move to Trash…"));
        frame.drop_without_applying_deltas();
        assert!(matches!(
            click(&state, false, "Back to selection"),
            Some(Command::CloseInspection)
        ));
    }

    #[test]
    fn a_held_enter_cannot_confirm_even_after_focus_changes() {
        if !crate::trash::available() {
            return;
        }
        let mut state = rejected_selection();
        state.inspection = Some(ready(1));
        let context = egui::Context::default();
        context.enable_accesskit();
        let (frame, command) = draw(&context, &state, Vec::new());
        assert!(command.is_none());
        let opener = node(&frame, "Move to Trash…");
        frame.drop_without_applying_deltas();
        let (frame, command) = draw(
            &context,
            &state,
            vec![access(Action::Focus, opener), key(egui::Key::Enter, true)],
        );
        assert!(command.is_none());
        frame.drop_without_applying_deltas();
        let (frame, command) = draw(&context, &state, Vec::new());
        assert!(command.is_none());
        let tree = frame.platform_output.accesskit_update.as_ref().unwrap();
        assert_eq!(tree.focus, node(&frame, "Cancel"));
        assert!(has_text(&frame, "Move 1 file to Trash?"));
        assert!(has_text(&frame, "42 B"));
        assert!(has_text(
            &frame,
            "All known copies selected in 1 duplicate group."
        ));
        let confirm = node(&frame, "Move to Trash");
        frame.drop_without_applying_deltas();
        let (frame, command) = draw(
            &context,
            &state,
            vec![access(Action::Focus, confirm), key(egui::Key::Enter, true)],
        );
        assert!(command.is_none());
        frame.drop_without_applying_deltas();
        let (frame, command) = draw(&context, &state, vec![key(egui::Key::Enter, false)]);
        assert!(command.is_none());
        frame.drop_without_applying_deltas();
        let (frame, command) = draw(&context, &state, vec![key(egui::Key::Enter, true)]);
        assert!(matches!(command, Some(Command::MoveToTrash(1))));
        frame.drop_without_applying_deltas();
    }

    #[test]
    fn escape_cancels_the_modal_and_consumes_repeats() {
        if !crate::trash::available() {
            return;
        }
        let mut state = rejected_selection();
        state.inspection = Some(ready(1));
        let context = egui::Context::default();
        let _ = open_confirmation(&context, &state);
        let escape_frame = || {
            context
                .run_ui(input(vec![key(egui::Key::Escape, true)]), |ui| {
                    assert!(
                        show_list(ui, &state, false, &mut Launcher::new())
                            .1
                            .is_none()
                    );
                    assert!(!ui.input(|input| input.key_pressed(egui::Key::Escape)));
                })
                .drop_without_applying_deltas();
        };
        escape_frame();
        let (frame, command) = draw(&context, &state, Vec::new());
        assert!(command.is_none());
        assert!(!has_text(&frame, "Move 1 file to Trash?"));
        let tree = frame.platform_output.accesskit_update.as_ref().unwrap();
        assert_eq!(tree.focus, node(&frame, "Move to Trash…"));
        frame.drop_without_applying_deltas();
        escape_frame();
    }

    #[test]
    fn a_stale_modal_click_cannot_confirm_a_new_inspection() {
        if !crate::trash::available() {
            return;
        }
        let mut state = rejected_selection();
        state.inspection = Some(ready(1));
        let context = egui::Context::default();
        let stale_confirm = open_confirmation(&context, &state);
        state.inspection = Some(ready(2));
        let (frame, command) = draw(&context, &state, vec![access(Action::Click, stale_confirm)]);
        assert!(command.is_none());
        assert!(!has_text(&frame, "Move 1 file to Trash?"));
        frame.drop_without_applying_deltas();
    }

    #[test]
    fn moving_disables_navigation_and_offers_stop() {
        let mut state = rejected_selection();
        state.inspection = Some(Inspection::Moving {
            total: 3,
            moved: 1,
            failed: 0,
        });
        assert!(click(&state, false, "Review").is_none());
        assert!(click(&state, false, "Refresh").is_none());
        assert!(matches!(
            click(&state, false, "Stop after this file"),
            Some(Command::StopTrash)
        ));
    }

    #[test]
    fn results_show_unattempted_files_and_the_retryable_failure() {
        let mut state = rejected_selection();
        state.trash_report = Some(crate::library::TrashReport {
            total: 4,
            moved: 1,
            failed: 1,
        });
        state.rows[0].rejection.as_mut().unwrap().failure = Some("Drive is read-only.".into());
        // Fit the action rows and the failure at the end of the file
        // in the scroll area so both are painted in the same frame.
        let frame = egui::Context::default().run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(430.0, 680.0))),
                ..Default::default()
            },
            |ui| {
                assert!(
                    show_list(ui, &state, false, &mut Launcher::new())
                        .1
                        .is_none()
                );
            },
        );
        let report = has_text(&frame, "1 moved to Trash · 1 failed · 2 not attempted");
        let failure = has_text(&frame, "Couldn’t move to Trash · Drive is read-only.");
        frame.drop_without_applying_deltas();
        assert!(report && failure);
    }

    fn ready(id: u64) -> Inspection {
        Inspection::Ready {
            id,
            direct: false,
            warnings: crate::catalog::Warnings {
                all_selected: 1,
                unverified: 0,
                unhashed: 0,
                excluded: 0,
            },
        }
    }

    fn direct_ready(id: u64) -> Inspection {
        Inspection::Ready {
            id,
            direct: true,
            warnings: crate::catalog::Warnings {
                all_selected: 1,
                unverified: 2,
                unhashed: 3,
                excluded: 4,
            },
        }
    }

    fn open_confirmation(context: &egui::Context, state: &Snapshot) -> NodeId {
        context.enable_accesskit();
        let (frame, command) = draw(context, state, Vec::new());
        assert!(command.is_none());
        let opener = node(&frame, "Move to Trash…");
        frame.drop_without_applying_deltas();
        let (frame, command) = draw(context, state, vec![access(Action::Click, opener)]);
        assert!(command.is_none());
        frame.drop_without_applying_deltas();
        let (frame, command) = draw(context, state, Vec::new());
        assert!(command.is_none());
        let confirm = node(&frame, "Move to Trash");
        frame.drop_without_applying_deltas();
        confirm
    }

    fn draw(
        context: &egui::Context,
        state: &Snapshot,
        events: Vec<egui::Event>,
    ) -> (egui::FullOutput, Option<Command>) {
        let mut command = None;
        let frame = context.run_ui(input(events), |ui| {
            if let Some(result) = show_list(ui, state, false, &mut Launcher::new()).1 {
                assert!(command.replace(result).is_none());
            }
        });
        (frame, command)
    }

    fn open_filters(context: &egui::Context, state: &Snapshot) {
        let (frame, command) = draw(context, state, Vec::new());
        assert!(command.is_none());
        let trigger = node(&frame, "Filters");
        frame.drop_without_applying_deltas();
        let (frame, command) = draw(context, state, vec![access(Action::Click, trigger)]);
        assert!(command.is_none());
        assert!(filters_open(context));
        frame.drop_without_applying_deltas();
    }

    fn node(frame: &egui::FullOutput, label: &str) -> NodeId {
        frame
            .platform_output
            .accesskit_update
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .find_map(|(id, node)| (node.label() == Some(label)).then_some(*id))
            .unwrap_or_else(|| panic!("Missing {label}"))
    }

    fn access(action: Action, target_node: NodeId) -> egui::Event {
        egui::Event::AccessKitActionRequest(ActionRequest {
            action,
            target_tree: TreeId::ROOT,
            target_node,
            data: None,
        })
    }

    fn key(key: egui::Key, pressed: bool) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn has_text(frame: &egui::FullOutput, label: &str) -> bool {
        frame
            .shapes
            .iter()
            .any(|clipped| matches!(&clipped.shape, egui::Shape::Text(text) if text.galley.text() == label))
    }

    fn rejected_selection() -> Snapshot {
        let dir = Fixture::new();
        let path = dir
            .0
            .join("Photos d'été/Trip/Day one/Long filename (1).jpg");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, [1; 42]).unwrap();
        let mut catalog = Catalog::open(&dir.database()).unwrap();
        catalog.add(std::slice::from_ref(&dir.0), false).unwrap();
        catalog.merge(&[Observation::read(&path).unwrap()]).unwrap();
        let token = catalog.current(1).unwrap().unwrap();
        catalog.decide(token, Decision::Delete).unwrap();
        catalog.begin_rejections().unwrap();
        // Model a checked file even on volumes without stable IDs.
        let mut rows = catalog.rejections(0, PAGE_SIZE, false).unwrap();
        rows[0].selected = true;
        let details = rows[0].rejection.as_mut().unwrap();
        let selection = crate::catalog::Totals {
            count: 1,
            bytes: 42,
            eligible: 1,
            blocked: 0,
            blocked_bytes: 0,
            selected: 1,
            selected_bytes: 42,
        };
        details.issue = None;

        details.folder = selection;
        details.drive = selection;
        Snapshot {
            page: Page::Rejected,
            rows,
            selection,
            ..Snapshot::default()
        }
    }

    fn kept_selection_fixture() -> Snapshot {
        let fixture = Fixture::new();
        let path = fixture.0.join("Photos/2027/Trip/frame.jpg");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, []).unwrap();
        let mut catalog = Catalog::open(&fixture.database()).unwrap();
        catalog
            .add(std::slice::from_ref(&fixture.0), false)
            .unwrap();
        catalog.merge(&[Observation::read(&path).unwrap()]).unwrap();
        let token = catalog
            .next_candidate(Sort::Path, None, false)
            .unwrap()
            .unwrap();
        catalog.decide(token, Decision::Keep).unwrap();
        catalog.begin_scan().unwrap();
        Snapshot {
            page: Page::Kept,
            rows: catalog.saved(Decision::Keep, 0, PAGE_SIZE).unwrap(),
            ..Snapshot::default()
        }
    }

    #[test]
    fn desktop_tabs_do_not_move_on_press_or_selection() {
        for width in [430.0, 900.0] {
            let context = egui::Context::default();
            crate::desktop::configure(&context);
            context.enable_accesskit();
            let tabs = |page, events| {
                let state = Snapshot {
                    page,
                    ..Snapshot::default()
                };
                let frame = context.run_ui(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(
                            egui::Pos2::ZERO,
                            vec2(width, 360.0),
                        )),
                        ..input(events)
                    },
                    |ui| {
                        show_list(ui, &state, false, &mut Launcher::new());
                    },
                );
                let tree = frame.platform_output.accesskit_update.as_ref().unwrap();
                let rects =
                    ["Review", "Folders", "Kept", "Skipped", "Deleted", "Refresh"].map(|label| {
                        tree.nodes
                            .iter()
                            .find(|(_, node)| node.label() == Some(label))
                            .unwrap()
                            .1
                            .bounds()
                            .unwrap()
                    });
                frame.drop_without_applying_deltas();
                rects
            };
            let initial = tabs(Page::Review, vec![]);
            assert!(
                initial[5].y0 < initial[0].y1,
                "Refresh must fit beside the tabs"
            );
            for page in [Page::Folders, Page::Kept, Page::Skipped, Page::Rejected] {
                assert_eq!(tabs(page, vec![]), initial);
            }
            let skipped = initial[3];
            #[expect(clippy::cast_possible_truncation)]
            let pos = egui::pos2(skipped.x0 as f32 + 5.0, skipped.y0 as f32 + 5.0);
            let press = egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            };
            assert_eq!(
                tabs(Page::Review, vec![egui::Event::PointerMoved(pos), press]),
                initial
            );
        }
    }

    #[test]
    fn desktop_toolbar_preserves_the_preview_with_active_filters_and_scan_progress() {
        let state = Snapshot {
            page: Page::Review,
            sort: Sort::Newest,
            scanning: true,
            found: 100_000,
            problems: 100,
            filters: ReviewFilters::parse(None, "1", "5", true).unwrap(),
            error: Some("A very long path in an error message/".repeat(90)),
            ..Snapshot::default()
        };
        let context = egui::Context::default();
        crate::desktop::configure(&context);
        for size in [vec2(430.0, 360.0), vec2(900.0, 680.0)] {
            let frame = context.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, size)),
                    ..Default::default()
                },
                |ui| {
                    let viewport = show_list(ui, &state, false, &mut Launcher::new())
                        .0
                        .unwrap();
                    assert!(viewport.height() >= 230.0, "Review bounds are {viewport:?}");
                },
            );
            for label in ["Review", "Folders", "Skipped", "Filters active", "First"] {
                assert!(has_text(&frame, label), "Missing {label}");
            }
            frame.drop_without_applying_deltas();
        }
    }

    #[test]
    fn long_error_leaves_review_space_at_minimum_window_size() {
        let state = Snapshot {
            page: Page::Review,
            sort: Sort::Newest,
            scanning: true,
            found: 10_000,
            problems: 100,
            error: Some("A very long path in an error message/".repeat(90)),
            ..Snapshot::default()
        };
        let mut layout = None;
        egui::Context::default()
            .run_ui(input(Vec::new()), |ui| {
                layout = Some((
                    ui.max_rect(),
                    show_list(ui, &state, false, &mut Launcher::new()).0,
                ));
            })
            .drop_without_applying_deltas();
        let (window, viewport) = layout.unwrap();
        let viewport = viewport.unwrap();
        assert!(window.contains_rect(viewport));
        assert!(viewport.height() >= 230.0, "Review bounds are {viewport:?}");
    }

    fn show_list(
        ui: &mut Ui,
        state: &Snapshot,
        busy: bool,
        launcher: &mut Launcher,
    ) -> (Option<Rect>, Option<Command>) {
        show(ui, state, busy, launcher, &mut Grid::default())
    }

    fn click(state: &Snapshot, busy: bool, label: &str) -> Option<Command> {
        let mut launcher = Launcher::new();
        click_widgets(vec2(430.0, 360.0), &[label], |ui| {
            show_list(ui, state, busy, &mut launcher).1
        })
    }

    fn input(events: Vec<egui::Event>) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(430.0, 360.0))),
            events,
            ..egui::RawInput::default()
        }
    }
}
