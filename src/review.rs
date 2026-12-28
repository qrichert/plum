//! Track temporary review decisions without touching files on disk.

use std::mem;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Keep,
    Delete,
    Skip,
}

struct File {
    path: PathBuf,
    decision: Option<Decision>,
}

pub struct Review {
    // Indices distinguish repeated paths and keep decided files
    // accessible when browsing the current pass.
    files: Vec<File>,
    order: Vec<usize>,
    cursor: usize,
    queue_position: Option<usize>,
    skipped: Vec<usize>,
    kept: usize,
    rejected: usize,
    history: Vec<ReviewStep>,
}

enum ReviewStep {
    Decision {
        cursor: usize,
        previous: Option<Decision>,
        skip_position: Option<usize>,
    },
    StartedSkippedPass(Vec<usize>),
}

impl Review {
    pub fn new(paths: Vec<PathBuf>) -> Self {
        Self {
            queue_position: (!paths.is_empty()).then_some(1),
            order: (0..paths.len()).collect(),
            files: paths
                .into_iter()
                .map(|path| File {
                    path,
                    decision: None,
                })
                .collect(),
            cursor: 0,
            skipped: Vec::new(),
            kept: 0,
            rejected: 0,
            history: Vec::new(),
        }
    }

    pub fn current(&self) -> Option<&Path> {
        self.current_index()
            .map(|index| self.files[index].path.as_path())
    }

    /// Repeated arguments are distinct even when their paths match.
    pub fn current_index(&self) -> Option<usize> {
        self.order.get(self.cursor).copied()
    }

    pub fn current_decision(&self) -> Option<Decision> {
        self.files[*self.order.get(self.cursor)?].decision
    }

    pub const fn queue_position(&self) -> Option<usize> {
        self.queue_position
    }

    pub fn next(&mut self) -> bool {
        if self.cursor + 1 >= self.order.len() {
            return false;
        }
        self.move_to(self.cursor + 1);
        true
    }

    pub fn previous(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        self.move_to(self.cursor - 1);
        true
    }

    pub fn jump_first(&mut self) -> bool {
        let first = if self.remaining() > 0 {
            self.order
                .iter()
                .position(|&i| self.files[i].decision.is_none())
        } else {
            self.skipped
                .first()
                .and_then(|first| self.order.iter().position(|i| i == first))
        };
        let Some(position) = first else {
            return false;
        };
        if position == self.cursor {
            return false;
        }
        self.move_to(position);
        true
    }

    /// Jump within the pass without changing decisions or skip order.
    pub fn jump_random(&mut self) -> bool {
        let target = (self.remaining() == 0).then_some(Decision::Skip);
        let mut candidates = self.order.iter().enumerate().filter(|&(position, &index)| {
            position != self.cursor && self.files[index].decision == target
        });
        let count = candidates.clone().count();
        if count == 0 {
            return false;
        }
        let (position, _) = candidates
            .nth(fastrand::usize(..count))
            .expect("The offset belongs to the filtered pass");
        self.move_to(position);
        true
    }

    pub fn decide(&mut self, decision: Decision) -> bool {
        let Some(&index) = self.order.get(self.cursor) else {
            return false;
        };
        let previous = self.files[index].decision;
        if previous != Some(decision) {
            let skip_position = self.replace_decision(index, Some(decision), None);
            self.history.push(ReviewStep::Decision {
                cursor: self.cursor,
                previous,
                skip_position,
            });
        }
        // Browsing may have left undecided files before the cursor.
        // One past the end displays the summary.
        let next = (self.cursor + 1..self.order.len())
            .chain(0..self.cursor)
            .find(|&position| self.files[self.order[position]].decision.is_none())
            .unwrap_or(self.order.len());
        self.move_to(next);
        true
    }

    pub fn undo(&mut self) -> bool {
        while let Some(step) = self.history.pop() {
            match step {
                ReviewStep::Decision {
                    cursor,
                    previous,
                    skip_position,
                } => {
                    self.replace_decision(self.order[cursor], previous, skip_position);
                    self.move_to(cursor);
                    return true;
                }
                ReviewStep::StartedSkippedPass(order) => {
                    // Undo the preceding decision across the pass
                    // boundary. Starting a pass is not a decision.
                    self.skipped = mem::replace(&mut self.order, order);
                    for &index in &self.skipped {
                        self.files[index].decision = Some(Decision::Skip);
                    }
                }
            }
        }
        false
    }

    pub const fn can_undo(&self) -> bool {
        !self.history.is_empty()
    }

    pub const fn remaining(&self) -> usize {
        self.files.len() - self.kept - self.rejected - self.skipped.len()
    }

    pub const fn skipped(&self) -> usize {
        self.skipped.len()
    }

    pub const fn kept(&self) -> usize {
        self.kept
    }

    pub const fn rejected(&self) -> usize {
        self.rejected
    }

    pub fn review_skipped(&mut self) {
        if self.current().is_some() || self.skipped.is_empty() {
            return;
        }
        let order = mem::replace(&mut self.order, mem::take(&mut self.skipped));
        self.history.push(ReviewStep::StartedSkippedPass(order));
        for &index in &self.order {
            self.files[index].decision = None;
        }
        self.move_to(0);
    }

    fn move_to(&mut self, cursor: usize) {
        self.cursor = cursor;
        // PERF: Only count pending arguments when navigating, never
        // on every frame of a playing video.
        self.queue_position = (cursor < self.order.len() && self.current_decision().is_none())
            .then(|| {
                1 + self.order[..cursor]
                    .iter()
                    .filter(|&&index| self.files[index].decision.is_none())
                    .count()
            });
    }

    /// Return the former skip position so undo preserves skip order.
    fn replace_decision(
        &mut self,
        index: usize,
        decision: Option<Decision>,
        skip_position: Option<usize>,
    ) -> Option<usize> {
        let mut previous_position = None;
        match mem::replace(&mut self.files[index].decision, decision) {
            Some(Decision::Keep) => self.kept -= 1,
            Some(Decision::Delete) => self.rejected -= 1,
            Some(Decision::Skip) => {
                let position = self
                    .skipped
                    .iter()
                    .rposition(|&i| i == index)
                    .expect("A skipped file belongs to the skipped queue");
                self.skipped.remove(position);
                previous_position = Some(position);
            }
            None => {}
        }
        match decision {
            Some(Decision::Keep) => self.kept += 1,
            Some(Decision::Delete) => self.rejected += 1,
            Some(Decision::Skip) => self
                .skipped
                .insert(skip_position.unwrap_or(self.skipped.len()), index),
            None => {}
        }
        previous_position
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{Decision, Review};

    #[test]
    fn first_skips_decided_paths_then_follows_skip_order() {
        let mut review = Review::new(vec!["a.jpg".into(), "b.mp4".into(), "c.png".into()]);
        review.decide(Decision::Keep);
        review.jump_random();
        assert_eq!(review.current_index(), Some(2));
        assert!(review.jump_first());
        assert_eq!(review.current_index(), Some(1));
        assert!(!review.jump_first());
        review.next();
        review.decide(Decision::Skip);
        review.decide(Decision::Skip);
        assert!(review.jump_first());
        assert_eq!(review.current_index(), Some(2));
        assert_eq!(review.skipped(), 2);
        review.undo();
        assert_eq!(review.current_index(), Some(1));
    }

    #[test]
    fn random_waits_for_the_last_undecided_file_before_visiting_skips() {
        let mut review = Review::new(vec!["a.jpg".into(), "b.mp4".into(), "c.png".into()]);
        review.decide(Decision::Skip);
        assert!(review.jump_random());
        assert_eq!(review.current_index(), Some(2));
        review.decide(Decision::Delete);
        assert!(!review.jump_random());
        assert_eq!(review.current_index(), Some(1));
        review.decide(Decision::Keep);
        assert!(review.jump_random());
        assert_eq!(review.current_index(), Some(0));
        assert_eq!(review.current_decision(), Some(Decision::Skip));
        assert_eq!(review.skipped(), 1);
        assert!(!review.jump_random());
        assert!(review.undo());
        assert_eq!(review.current_index(), Some(1));
    }

    #[test]
    fn duplicate_paths_keep_their_own_identity_through_a_skipped_pass() {
        let mut review = Review::new(vec!["same.mp4".into(), "same.mp4".into()]);
        assert_eq!(review.current_index(), Some(0));
        review.decide(Decision::Keep);
        assert_eq!(review.current_index(), Some(1));
        review.decide(Decision::Skip);
        assert_eq!(review.current_index(), None);
        review.review_skipped();
        assert_eq!(review.current_index(), Some(1));
        review.undo();
        assert_eq!(review.current_index(), Some(1));
    }

    #[test]
    fn decisions_follow_input_order() {
        let mut review = Review::new(vec!["z.jpg".into(), "a.mp4".into()]);

        assert_eq!(review.current(), Some(Path::new("z.jpg")));
        assert_eq!(review.remaining(), 2);
        assert!(review.decide(Decision::Keep));
        assert_eq!(review.current(), Some(Path::new("a.mp4")));
        assert_eq!(review.remaining(), 1);
        assert!(review.decide(Decision::Delete));
        assert_eq!(review.current(), None);
        assert_eq!(review.remaining(), 0);
        assert!(!review.decide(Decision::Delete));
    }

    #[test]
    fn browsing_visits_decided_files_without_adding_undo_steps() {
        let mut review = Review::new(vec!["a.jpg".into(), "b.mp4".into(), "c.png".into()]);

        assert!(review.decide(Decision::Keep));
        assert!(review.decide(Decision::Delete));
        assert!(review.previous());
        assert_eq!(review.current(), Some(Path::new("b.mp4")));
        assert_eq!(review.current_decision(), Some(Decision::Delete));
        assert!(review.previous());
        assert_eq!(review.current(), Some(Path::new("a.jpg")));
        assert_eq!(review.current_decision(), Some(Decision::Keep));
        assert!(review.next());
        assert!(review.next());
        assert_eq!(review.current(), Some(Path::new("c.png")));

        assert!(review.undo());
        assert_eq!(review.current(), Some(Path::new("b.mp4")));
        assert_eq!(review.current_decision(), None);
    }

    #[test]
    fn navigation_at_boundaries_preserves_the_current_view() {
        let mut review = Review::new(vec!["a.jpg".into()]);

        assert!(!review.previous());
        assert!(!review.next());
        assert_eq!(review.current(), Some(Path::new("a.jpg")));

        assert!(review.decide(Decision::Keep));
        assert!(!review.next());
        assert_eq!(review.current(), None);
        assert!(review.previous());
        assert_eq!(review.current(), Some(Path::new("a.jpg")));
    }

    #[test]
    fn deciding_wraps_to_an_earlier_undecided_file() {
        let mut review = Review::new(vec!["a.jpg".into(), "b.mp4".into()]);

        assert!(review.next());
        assert!(review.decide(Decision::Keep));
        assert_eq!(review.current(), Some(Path::new("a.jpg")));
        assert_eq!(review.remaining(), 1);
    }

    #[test]
    fn undo_restores_the_decision_replaced_by_a_correction() {
        let mut review = Review::new(vec!["a.jpg".into(), "b.mp4".into(), "c.png".into()]);

        assert!(review.decide(Decision::Keep));
        assert!(review.decide(Decision::Delete));
        assert!(review.previous());
        assert!(review.decide(Decision::Keep));
        assert_eq!(review.current(), Some(Path::new("c.png")));
        assert_eq!(review.kept(), 2);
        assert_eq!(review.rejected(), 0);

        assert!(review.undo());
        assert_eq!(review.current(), Some(Path::new("b.mp4")));
        assert_eq!(review.current_decision(), Some(Decision::Delete));
        assert_eq!(review.kept(), 1);
        assert_eq!(review.rejected(), 1);
    }

    #[test]
    fn repeating_a_decision_advances_without_adding_an_undo_step() {
        let mut review = Review::new(vec!["a.jpg".into()]);

        assert!(review.decide(Decision::Keep));
        assert!(review.previous());
        assert!(review.decide(Decision::Keep));
        assert_eq!(review.current(), None);

        assert!(review.undo());
        assert_eq!(review.current_decision(), None);
        assert!(!review.can_undo());
    }

    #[test]
    fn duplicate_paths_have_independent_decisions() {
        let mut review = Review::new(vec!["a.jpg".into(), "a.jpg".into()]);

        assert!(review.decide(Decision::Keep));
        assert_eq!(review.current(), Some(Path::new("a.jpg")));
        assert_eq!(review.current_decision(), None);
        assert!(review.decide(Decision::Delete));
        assert!(review.previous());
        assert_eq!(review.current_decision(), Some(Decision::Delete));
        assert!(review.previous());
        assert_eq!(review.current_decision(), Some(Decision::Keep));
    }

    #[test]
    fn skips_wait_for_next_pass_and_keep_their_order() {
        let mut review = Review::new(vec!["z.jpg".into(), "a.mp4".into(), "m.png".into()]);

        assert!(review.decide(Decision::Skip));
        assert_eq!(review.skipped(), 1);
        review.review_skipped();
        assert_eq!(review.current(), Some(Path::new("a.mp4")));
        assert!(review.decide(Decision::Skip));
        assert!(review.decide(Decision::Keep));
        assert_eq!(review.current(), None);
        assert_eq!(review.skipped(), 2);

        review.review_skipped();
        assert_eq!(review.skipped(), 0);
        assert_eq!(review.current(), Some(Path::new("z.jpg")));
        assert!(review.decide(Decision::Skip));
        assert_eq!(review.current(), Some(Path::new("a.mp4")));
        assert!(review.decide(Decision::Keep));
        assert_eq!(review.current(), None);
        assert_eq!(review.skipped(), 1);

        review.review_skipped();
        assert_eq!(review.current(), Some(Path::new("z.jpg")));
    }

    #[test]
    fn undo_reopens_finished_queue_in_reverse_decision_order() {
        let mut review = Review::new(vec!["z.jpg".into(), "a.mp4".into()]);

        assert!(!review.can_undo());
        assert!(review.decide(Decision::Keep));
        assert!(review.decide(Decision::Delete));
        assert_eq!(review.current(), None);

        assert!(review.can_undo());
        assert!(review.undo());
        assert_eq!(review.current(), Some(Path::new("a.mp4")));
        assert!(review.undo());
        assert_eq!(review.current(), Some(Path::new("z.jpg")));
        assert!(!review.can_undo());
        assert!(!review.undo());
    }

    #[test]
    fn undo_reverses_the_corresponding_decision_count() {
        let mut review = Review::new(vec!["z.jpg".into(), "a.mp4".into()]);

        assert!(review.decide(Decision::Keep));
        assert!(review.decide(Decision::Delete));
        assert_eq!(review.kept(), 1);
        assert_eq!(review.rejected(), 1);

        assert!(review.undo());
        assert_eq!(review.kept(), 1);
        assert_eq!(review.rejected(), 0);
        assert!(review.undo());
        assert_eq!(review.kept(), 0);
        assert_eq!(review.rejected(), 0);
    }

    #[test]
    fn undo_returns_a_corrected_skip_to_its_original_position() {
        let mut review = Review::new(vec!["a.jpg".into(), "b.mp4".into(), "c.png".into()]);

        assert!(review.next());
        assert!(review.decide(Decision::Skip));
        assert!(review.decide(Decision::Skip));
        assert!(review.decide(Decision::Skip));
        assert!(review.previous());
        assert_eq!(review.current(), Some(Path::new("c.png")));
        assert!(review.decide(Decision::Keep));
        assert_eq!(review.skipped(), 2);

        assert!(review.undo());
        assert_eq!(review.current_decision(), Some(Decision::Skip));
        assert!(review.decide(Decision::Skip));
        review.review_skipped();
        assert_eq!(review.current(), Some(Path::new("b.mp4")));
        assert!(review.next());
        assert_eq!(review.current(), Some(Path::new("c.png")));
        assert!(review.next());
        assert_eq!(review.current(), Some(Path::new("a.jpg")));
    }

    #[test]
    fn undo_restores_queue_across_skipped_passes() {
        let mut review = Review::new(vec!["z.jpg".into(), "a.mp4".into()]);

        assert!(review.decide(Decision::Skip));
        assert!(review.decide(Decision::Skip));
        review.review_skipped();
        assert!(review.decide(Decision::Skip));
        assert!(review.decide(Decision::Delete));
        review.review_skipped();

        assert!(review.undo());
        assert_eq!(review.current(), Some(Path::new("a.mp4")));
        assert_eq!(review.skipped(), 1);
        assert!(review.undo());
        assert_eq!(review.current(), Some(Path::new("z.jpg")));
        assert_eq!(review.skipped(), 0);
        assert!(review.undo());
        assert_eq!(review.current(), Some(Path::new("a.mp4")));
        assert_eq!(review.skipped(), 1);
        assert!(review.undo());
        assert_eq!(review.current(), Some(Path::new("z.jpg")));
        assert_eq!(review.skipped(), 0);
        assert_eq!(review.remaining(), 2);
        assert!(!review.can_undo());
    }
}
