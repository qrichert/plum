//! Track temporary review decisions without touching files on disk.

use std::collections::VecDeque;
use std::mem;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy)]
pub enum Decision {
    Keep,
    Delete,
    Skip,
}

pub struct Review {
    pending: VecDeque<PathBuf>,
    skipped: VecDeque<PathBuf>,
    kept: usize,
    rejected: usize,
    history: Vec<ReviewStep>,
}

impl Review {
    pub fn new(paths: Vec<PathBuf>) -> Self {
        Self {
            pending: paths.into(),
            skipped: VecDeque::new(),
            kept: 0,
            rejected: 0,
            history: Vec::new(),
        }
    }

    pub fn current(&self) -> Option<&Path> {
        self.pending.front().map(PathBuf::as_path)
    }

    pub fn decide(&mut self, decision: Decision) -> bool {
        let Some(path) = self.pending.pop_front() else {
            return false;
        };
        match decision {
            Decision::Keep => {
                self.kept += 1;
                self.history.push(ReviewStep::Kept(path));
            }
            Decision::Delete => {
                self.rejected += 1;
                self.history.push(ReviewStep::Rejected(path));
            }
            Decision::Skip => {
                self.skipped.push_back(path);
                self.history.push(ReviewStep::Skipped);
            }
        }
        true
    }

    pub fn undo(&mut self) -> bool {
        while let Some(step) = self.history.pop() {
            let path = match step {
                ReviewStep::Kept(path) => {
                    self.kept -= 1;
                    path
                }
                ReviewStep::Rejected(path) => {
                    self.rejected -= 1;
                    path
                }
                ReviewStep::Skipped => self
                    .skipped
                    .pop_back()
                    .expect("The most recent skip is at the back of the skipped queue"),
                ReviewStep::StartedSkippedPass => {
                    // Undo the preceding decision across the pass
                    // boundary. Starting a pass is not a decision.
                    mem::swap(&mut self.pending, &mut self.skipped);
                    continue;
                }
            };
            self.pending.push_front(path);
            return true;
        }
        false
    }

    pub const fn can_undo(&self) -> bool {
        !self.history.is_empty()
    }

    pub fn remaining(&self) -> usize {
        self.pending.len()
    }

    pub fn skipped(&self) -> usize {
        self.skipped.len()
    }

    pub const fn kept(&self) -> usize {
        self.kept
    }

    pub const fn rejected(&self) -> usize {
        self.rejected
    }

    pub fn review_skipped(&mut self) {
        if self.pending.is_empty() && !self.skipped.is_empty() {
            mem::swap(&mut self.pending, &mut self.skipped);
            self.history.push(ReviewStep::StartedSkippedPass);
        }
    }
}

enum ReviewStep {
    Kept(PathBuf),
    Rejected(PathBuf),
    Skipped,
    StartedSkippedPass,
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{Decision, Review};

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
