//! Isolate catalog and interface tests from the desktop and library.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use eframe::egui;

pub struct Fixture(pub PathBuf);

impl Fixture {
    pub fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "plum-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path.canonicalize().unwrap())
    }

    pub fn database(&self) -> PathBuf {
        self.0.join("index.sqlite3")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

/// Resolve each control from the current accessibility tree. Menus
/// need a layout pass after opening before their items are visible.
pub fn click_widgets<T>(
    size: egui::Vec2,
    labels: &[&str],
    mut draw: impl FnMut(&mut egui::Ui) -> Option<T>,
) -> Option<T> {
    use egui::accesskit::{Action, ActionRequest, TreeId};

    let context = egui::Context::default();
    context.enable_accesskit();
    let input = |events| egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
        events,
        ..egui::RawInput::default()
    };
    let mut command = None;
    for label in labels {
        let frame = context.run_ui(input(Vec::new()), |ui| {
            assert!(draw(ui).is_none());
        });
        let tree = frame.platform_output.accesskit_update.as_ref().unwrap();
        let target_node = tree
            .nodes
            .iter()
            .find_map(|(id, node)| (node.label() == Some(*label)).then_some(*id))
            .unwrap_or_else(|| {
                let widgets = tree
                    .nodes
                    .iter()
                    .filter_map(|(_, node)| node.label())
                    .collect::<Vec<_>>();
                panic!("Widget {label:?} is missing from {widgets:?}")
            });
        frame.drop_without_applying_deltas();
        let request = ActionRequest {
            action: Action::Click,
            target_tree: TreeId::ROOT,
            target_node,
            data: None,
        };
        context
            .run_ui(
                input(vec![egui::Event::AccessKitActionRequest(request)]),
                |ui| {
                    if let Some(result) = draw(ui) {
                        assert!(command.replace(result).is_none());
                    }
                },
            )
            .drop_without_applying_deltas();
    }
    command
}
