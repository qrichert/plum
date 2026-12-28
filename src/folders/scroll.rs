//! Keep a bounded, overlapping slice of saved files around the viewport.

use eframe::egui::{ScrollArea, Ui, vec2};

use crate::library::{Command, Inspection, PAGE_SIZE, Snapshot};

#[derive(Clone, Default)]
struct Position {
    offset: usize,
    // File ID and distance from the start of the loaded content.
    anchor: Option<(i64, f32)>,
    // A folder can start in any column of a database batch. Remember
    // the cuts between complete grid lines for the return trip.
    starts: Vec<usize>,
}

/// Record one top per file, shared by every card on a grid line.
pub(super) fn show(
    ui: &mut Ui,
    state: &Snapshot,
    draw: impl FnOnce(&mut Ui, &mut Vec<f32>),
) -> Option<Command> {
    let inspection = match state.inspection {
        Some(Inspection::Ready { id, .. }) => Some(id),
        _ => None,
    };
    let key = ("saved files", state.page, inspection, state.grid_view);
    let id = ui.make_persistent_id(key).with("position");
    let mut position = ui
        .data_mut(|data| data.remove_temp::<Position>(id))
        .unwrap_or_default();
    let shifted = position.anchor.is_some() && position.offset != state.offset;
    let scroll = ScrollArea::vertical()
        .id_salt(key)
        .auto_shrink([false, false])
        .animated(!shifted)
        .show(ui, |ui| {
            let mut tops = Vec::with_capacity(state.rows.len());
            draw(ui, &mut tops);
            debug_assert_eq!(tops.len(), state.rows.len());
            if shifted {
                position.realign(ui, state, &tops);
                return None;
            }

            // Include the line straddling the upper edge, even if a
            // wrapped path or a folder heading is taller than the view.
            let clip = ui.clip_rect();
            let top = tops.partition_point(|&y| y <= clip.top()).saturating_sub(1);
            let first = tops.partition_point(|&y| y < tops[top]);
            let end = tops.partition_point(|&y| y < clip.bottom()).max(first + 1);
            position.offset = state.offset;
            position.anchor = Some((
                state.rows[first].token.id,
                tops[first] - ui.max_rect().top(),
            ));
            position.request(state, &tops, first, end)
        });
    ui.data_mut(|data| data.insert_temp(id, position));
    scroll.inner
}

impl Position {
    fn request(&self, state: &Snapshot, tops: &[f32], first: usize, end: usize) -> Option<Command> {
        // PERF: Fetch before the last half batch comes into view.
        // Leave a full batch on the opposite side to avoid oscillating.
        let earlier = state.offset > 0 && first < PAGE_SIZE / 2;
        let later = state.has_more && tops.len() - end < PAGE_SIZE / 2;
        if !earlier && !later {
            return None;
        }
        let start = if earlier {
            self.starts
                .last()
                .copied()
                .unwrap_or_else(|| state.offset.saturating_sub(PAGE_SIZE))
        } else {
            let cut = first.saturating_sub(PAGE_SIZE);
            state.offset + tops.partition_point(|&y| y < tops[cut])
        };
        let limit = if later {
            tops.len() + PAGE_SIZE
        } else {
            (end + PAGE_SIZE).min(tops.len())
        };
        Some(Command::SavedWindow(start..state.offset + limit))
    }

    fn realign(&mut self, ui: &Ui, state: &Snapshot, tops: &[f32]) {
        if state.grid_view && state.offset > self.offset {
            self.starts.push(self.offset);
        } else {
            self.starts.retain(|&start| start < state.offset);
        }
        self.offset = state.offset;
        // Keep the same file at the same screen position without
        // guessing row heights. Discard the uncorrected layout pass.
        if let Some((id, previous)) = self.anchor.take()
            && let Some(index) = state.rows.iter().position(|row| row.token.id == id)
        {
            let current = tops[index] - ui.max_rect().top();
            ui.scroll_with_delta(vec2(0.0, previous - current));
        }
        ui.ctx()
            .request_discard("Keep the visible file in place while scrolling");
    }
}
