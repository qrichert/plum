//! Shared appearance for the desktop window and its menus.

use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontFamily, FontId, FontInsert, FontPriority,
    InsertFontFamily, Stroke, TextStyle, vec2,
};

pub const CANVAS: Color32 = Color32::from_rgb(25, 25, 29);
pub const SURFACE: Color32 = Color32::from_rgb(36, 36, 42);
pub const BORDER: Color32 = Color32::from_rgb(59, 59, 67);
pub const SECONDARY: Color32 = Color32::from_rgb(191, 191, 201);

pub fn configure(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Dark);
    // The system font provider fills missing glyphs. Prefer the
    // desktop face for ordinary text too, retaining egui's bundled
    // fallback on systems without one of these installed fonts.
    if let Some(data) = desktop_font() {
        ctx.add_font(FontInsert::new(
            "Desktop",
            data,
            vec![InsertFontFamily {
                family: FontFamily::Proportional,
                priority: FontPriority::Highest,
            }],
        ));
    }
    ctx.global_style_mut(|style| {
        style
            .text_styles
            .insert(TextStyle::Heading, FontId::proportional(17.0));
        style
            .text_styles
            .insert(TextStyle::Body, FontId::proportional(14.0));
        style
            .text_styles
            .insert(TextStyle::Button, FontId::proportional(13.0));
        style.spacing.interact_size.y = 23.0;
        style.spacing.button_padding = vec2(8.0, 3.0);
        style.spacing.item_spacing = vec2(7.0, 5.0);
        let visuals = &mut style.visuals;
        visuals.panel_fill = CANVAS;
        visuals.window_fill = SURFACE;
        visuals.window_stroke = Stroke::new(1.0, BORDER);
        visuals.menu_corner_radius = CornerRadius::same(10);
        visuals.window_corner_radius = CornerRadius::same(12);
        visuals.extreme_bg_color = Color32::from_rgb(20, 20, 24);
        visuals.weak_text_color = Some(SECONDARY);
        visuals.selection.bg_fill = Color32::from_rgb(71, 82, 143);
        visuals.selection.stroke = Stroke::new(1.5, Color32::WHITE);
        let widgets = &mut visuals.widgets;
        widgets.noninteractive.fg_stroke = Stroke::new(1.0, Color32::from_gray(239));
        widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
        for (state, fill) in [
            (&mut widgets.inactive, Color32::from_rgb(58, 58, 66)),
            (&mut widgets.hovered, Color32::from_rgb(77, 77, 88)),
            (&mut widgets.active, Color32::from_rgb(84, 88, 114)),
            (&mut widgets.open, Color32::from_rgb(71, 74, 94)),
        ] {
            state.bg_fill = fill;
            state.weak_bg_fill = fill;
            state.corner_radius = CornerRadius::same(7);
            state.fg_stroke.color = Color32::from_gray(245);
            state.expansion = 0.0;
        }
        widgets.inactive.bg_stroke = Stroke::new(1.0, Color32::from_white_alpha(20));
        widgets.hovered.bg_stroke = Stroke::new(1.0, Color32::from_white_alpha(90));
        // Egui rounds button margins to whole points. A fractional
        // press stroke shifts the following tabs until release.
        widgets.active.bg_stroke = Stroke::new(1.0, Color32::from_rgb(134, 172, 255));
    });
}

/// A fast acknowledgement can arrive just one frame after a click.
/// Delay dimming for 150 ms while blocking input immediately.
pub fn short_wait(ui: &egui::Ui, id: egui::Id, waiting: bool) -> bool {
    if !waiting {
        ui.data_mut(|data| data.remove::<f64>(id));
        return false;
    }
    let now = ui.input(|input| input.time);
    let deadline = ui.data_mut(|data| *data.get_temp_mut_or_insert_with(id, || now + 0.15));
    if now < deadline {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_secs_f64(deadline - now));
        true
    } else {
        false
    }
}

pub fn track_request(ui: &egui::Ui, busy: bool) {
    let brief = short_wait(ui, egui::Id::unique("library wait"), busy);
    ui.data_mut(|data| data.insert_temp(egui::Id::unique("brief request"), brief));
}

fn brief_request(ui: &egui::Ui) -> bool {
    ui.data(|data| {
        data.get_temp(egui::Id::unique("brief request"))
            .unwrap_or(false)
    })
}

/// Keep an unavailable control dim even when its neighbors are
/// waiting briefly for a library request.
pub trait LibraryUi {
    fn add_ready(
        &mut self,
        busy: bool,
        available: bool,
        widget: impl egui::Widget,
    ) -> egui::Response;
    fn block_input(&mut self);
}

impl LibraryUi for egui::Ui {
    fn add_ready(
        &mut self,
        busy: bool,
        available: bool,
        widget: impl egui::Widget,
    ) -> egui::Response {
        if !busy || !available {
            return self.add_enabled(available, widget);
        }
        let opacity = self.opacity();
        self.add_enabled(false, |ui: &mut egui::Ui| {
            if brief_request(ui) {
                ui.set_opacity(opacity);
            }
            ui.add(widget)
        })
    }

    fn block_input(&mut self) {
        let opacity = self.opacity();
        self.disable();
        if brief_request(self) {
            self.set_opacity(opacity);
        }
    }
}

/// Draw the chevron even when the font has no dropdown glyph.
pub fn chevron(color: Color32) -> egui::Atom<'static> {
    egui::Atom::paint(vec2(9.0, 6.0), move |ui, args| {
        let center = args.rect.center();
        ui.painter().line(
            vec![
                center + vec2(-3.5, -1.5),
                center + vec2(0.0, 2.0),
                center + vec2(3.5, -1.5),
            ],
            Stroke::new(1.5, color),
        );
    })
}

fn desktop_font() -> Option<FontData> {
    #[cfg(target_os = "macos")]
    let paths = ["/System/Library/Fonts/SFNS.ttf"];
    #[cfg(windows)]
    let paths = [std::path::PathBuf::from(std::env::var_os("WINDIR")?).join("Fonts/segoeui.ttf")];
    #[cfg(not(any(windows, target_os = "macos")))]
    let paths = [
        "/usr/share/fonts/truetype/ubuntu/Ubuntu-R.ttf",
        "/usr/share/fonts/cantarell/Cantarell-VF.otf",
        "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
        "/usr/share/fonts/noto/NotoSans-Regular.ttf",
    ];
    paths
        .into_iter()
        .find_map(|path| std::fs::read(path).ok())
        .map(FontData::from_owned)
}
