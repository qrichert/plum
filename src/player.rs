//! Play a single local file on the window's OpenGL context.

use std::ffi::{CStr, CString, c_void};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use eframe::egui::{self, Color32, Rect, TextureId, pos2};
use eframe::glow::{self, HasContext as _};
use libmpv2::Mpv;
use libmpv2::events::Event;
use libmpv2::render::{
    OpenGLInitParams, RenderContext, RenderParam, RenderParamApiType, mpv_render_update,
};

type Error = Box<dyn std::error::Error + Send + Sync>;

pub fn engine() -> libmpv2::Result<Mpv> {
    Mpv::with_initializer(|init| {
        // SECURITY: Keep scripts, file references and searches for
        // adjacent media out of the review path.
        init.set_option("config", "no")?;
        init.set_option("load-scripts", "no")?;
        init.set_option("access-references", "no")?;
        init.set_option("sub-auto", "no")?;
        init.set_option("audio-file-auto", "no")?;
        init.set_option("cover-art-auto", "no")?;
        init.set_option("vo", "libmpv")?;
        init.set_option("osc", "no")?;
        init.set_option("osd-level", "0")?;
        init.set_option("pause", "yes")?;
        init.set_option("mute", "yes")?;
        init.set_option("keep-open", "always")?;
        init.set_option("image-display-duration", "inf")?;
        // Never let the render call sleep while it owns the UI thread.
        init.set_option("video-timing-offset", "0")
    })
}

pub struct Player<'a> {
    mpv: &'a Mpv,
    renderer: RenderContext<'a>,
    target: Option<Surface>,
    pub state: State,
    seeking: bool,
    resume_video: bool,
}

#[derive(Debug)]
pub enum State {
    Idle,
    WaitingForStart,
    Loading,
    Image,
    Video,
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Playback {
    Toggle,
    Mute,
    Seek(i32),
    Jump(f64),
    Volume(f64),
    Speed(f64),
}

impl<'a> Player<'a> {
    pub fn new(mpv: &'a Mpv, creation: &eframe::CreationContext<'_>) -> Result<Self, Error> {
        let resolve = creation
            .get_proc_address
            .clone()
            .ok_or("OpenGL is unavailable")?;
        let renderer = mpv.create_render_context([
            RenderParam::ApiType(RenderParamApiType::OpenGl),
            RenderParam::InitParams(OpenGLInitParams {
                get_proc_address: resolve_symbol,
                ctx: resolve,
            }),
        ])?;
        Ok(Self {
            mpv,
            renderer,
            target: None,
            state: State::Idle,
            seeking: false,
            resume_video: false,
        })
    }

    pub fn open(&mut self, path: Option<&Path>) {
        // Loading pauses mpv. Photos and failed previews must not
        // overwrite the last video's playback state.
        if let Some(playing) = self.state.playing(self.mpv) {
            self.resume_video = playing;
        }
        self.seeking = false;
        self.state =
            State::open(self.mpv, path).unwrap_or_else(|error| State::Failed(error.to_string()));
    }

    pub fn draw(&mut self, ui: &egui::Ui, frame: &mut eframe::Frame, rect: Rect) {
        if let Err(error) = self.paint(ui, frame, rect) {
            self.state = State::Failed(error.to_string());
        }
    }

    pub const fn loading_or_seeking(&self) -> bool {
        self.state.loading_or_seeking(self.seeking)
    }

    pub fn control(&mut self, action: Playback) -> libmpv2::Result<()> {
        match action {
            Playback::Toggle => self.mpv.command("cycle", &["pause"]),
            Playback::Mute => self.mpv.command("cycle", &["mute"]),
            Playback::Speed(rate) => self.mpv.set_property("speed", rate),
            Playback::Volume(volume) => {
                self.mpv.set_property("volume", volume)?;
                self.mpv.set_property("mute", false)
            }
            Playback::Seek(seconds) => self.seek(f64::from(seconds), "relative+exact"),
            Playback::Jump(percent) => self.seek(percent, "absolute-percent+exact"),
        }
    }

    pub fn paused(&self) -> bool {
        self.state.playing(self.mpv) != Some(true)
    }

    pub fn pause_for_external(&mut self) -> libmpv2::Result<()> {
        if self.state.loading() {
            // Opening during loading must also suppress auto-resume.
            self.resume_video = false;
        } else if matches!(self.state, State::Video) {
            // A toggle could restart a video that just reached its end.
            self.mpv.set_property("pause", true)?;
        }
        Ok(())
    }

    pub fn muted(&self) -> bool {
        self.mpv.get_property::<String>("mute").as_deref() == Ok("yes")
    }

    pub fn number(&self, property: &str) -> Option<f64> {
        self.mpv
            .get_property::<f64>(property)
            .ok()
            .filter(|v| v.is_finite())
    }

    fn seek(&mut self, amount: f64, mode: &str) -> libmpv2::Result<()> {
        self.mpv.command("seek", &[&amount.to_string(), mode])?;
        self.seeking = true;
        Ok(())
    }

    fn paint(&mut self, ui: &egui::Ui, frame: &mut eframe::Frame, rect: Rect) -> Result<(), Error> {
        if matches!(self.state, State::Idle | State::Failed(_)) {
            return Ok(());
        }
        let scale = ui.ctx().pixels_per_point();
        // Convert viewport points to physical framebuffer pixels.
        let size = (rect.size() * scale).round();
        #[expect(clippy::cast_possible_truncation)]
        let (width, height) = (size.x as i32, size.y as i32);
        if width < 1 || height < 1 {
            return Ok(());
        }
        let was_loading = self.state.loading();
        self.read_events()?;
        if self.target.is_none() {
            self.target = Some(Surface::new(frame)?);
        }
        let target = self
            .target
            .as_mut()
            .expect("The surface was initialized above");
        let resized = target.resize(width, height)?;
        // SAFETY: Egui leaves blending on in our shared context.
        // Libmpv requires the default blend state for intermediate
        // passes or the decoded frame can be mostly black.
        unsafe {
            target.gl.disable(glow::BLEND);
            target.gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
        }
        let updated = self.renderer.update()? & mpv_render_update::Frame != 0;
        if resized || updated || (was_loading && !self.state.loading()) {
            target.render(&self.renderer)?;
        }
        // A seek also emits `PlaybackRestart`. Only the first frame
        // of a new video may resume playback.
        if was_loading && matches!(self.state, State::Video) && self.resume_video {
            self.mpv.set_property("pause", false)?;
        }
        if !self.state.loading() {
            let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
            ui.painter().image(target.id, rect, uv, Color32::WHITE);
        }
        // PERF: Stop polling when paused. While loading, mpv may need
        // the first frame drawn before it signals playback restart.
        if self.loading_or_seeking() {
            ui.ctx().request_repaint_after(Duration::from_millis(10));
        } else if matches!(self.state, State::Video) && !self.paused() {
            ui.ctx().request_repaint();
        }
        Ok(())
    }

    fn read_events(&mut self) -> Result<(), Error> {
        while let Some(event) = self.mpv.wait_event(0.0) {
            if matches!(event, Ok(Event::PlaybackRestart)) {
                self.seeking = false;
            }
            self.state.receive(self.mpv, event)?;
        }
        Ok(())
    }
}

impl State {
    pub const fn loading(&self) -> bool {
        matches!(self, Self::WaitingForStart | Self::Loading)
    }

    const fn loading_or_seeking(&self, seeking: bool) -> bool {
        self.loading() || (seeking && matches!(self, Self::Video))
    }

    fn playing(&self, mpv: &Mpv) -> Option<bool> {
        matches!(self, Self::Video)
            .then(|| mpv.get_property::<String>("pause").as_deref() == Ok("no"))
    }

    fn open(mpv: &Mpv, path: Option<&Path>) -> Result<Self, Error> {
        mpv.set_property("pause", true)?;
        mpv.command("stop", &[])?;
        let Some(path) = path else {
            return Ok(Self::Idle);
        };
        if !path.is_file() {
            return Err("File unavailable".into());
        }
        let name = path.to_str().ok_or("Unsupported file name")?;
        mpv.command("loadfile", &[name, "replace"])?;
        Ok(Self::WaitingForStart)
    }

    fn receive(&mut self, mpv: &Mpv, event: libmpv2::Result<Event<'_>>) -> Result<(), Error> {
        // File changes are serialized. Ignore the preceding file's
        // queued end and seek events until the next start arrives.
        if matches!(self, Self::WaitingForStart) {
            if matches!(event, Ok(Event::StartFile)) {
                *self = Self::Loading;
            }
            return Ok(());
        }
        match event.map_err(|error| {
            eprintln!("Decoder error: {error}");
            "Unsupported or damaged media"
        })? {
            Event::PlaybackRestart if self.loading() => {
                mpv.get_property::<i64>("width")
                    .map_err(|_| "No visual track")?;
                let image = mpv.get_property::<String>("current-tracks/video/image");
                *self = if image.as_deref() == Ok("yes") {
                    Self::Image
                } else {
                    Self::Video
                };
            }
            Event::EndFile(_) if self.loading() => return Err("No playable frames".into()),
            Event::QueueOverflow => return Err("Lost playback events".into()),
            _ => {}
        }
        Ok(())
    }
}

type Resolve = Arc<dyn Fn(&CStr) -> *const c_void + Send + Sync>;

fn resolve_symbol(resolve: &Resolve, name: &str) -> *mut c_void {
    CString::new(name).map_or(std::ptr::null_mut(), |name| resolve(&name).cast_mut())
}

// PERF: Reuse a single GPU texture. Reading frames back through
// system memory would put a full image copy on every repaint.
struct Surface {
    gl: Arc<glow::Context>,
    framebuffer: glow::Framebuffer,
    texture: glow::Texture,
    id: TextureId,
    size: (i32, i32),
}

impl Surface {
    fn new(frame: &mut eframe::Frame) -> Result<Self, Error> {
        let gl = frame.gl().cloned().ok_or("Missing OpenGL context")?;
        // SAFETY: Eframe makes this window's context current for UI
        // callbacks. All use and cleanup stay on the same thread.
        unsafe {
            let texture = gl.create_texture()?;
            let id = frame.register_native_glow_texture(texture);
            let framebuffer = gl.create_framebuffer()?;
            Ok(Self {
                gl,
                framebuffer,
                texture,
                id,
                size: (0, 0),
            })
        }
    }

    fn resize(&mut self, width: i32, height: i32) -> Result<bool, Error> {
        if self.size == (width, height) {
            return Ok(false);
        }
        let gl = &self.gl;
        // SAFETY: The texture and framebuffer belong to this context.
        // Null pixel data allocates storage for the renderer to fill.
        let complete = unsafe {
            gl.bind_texture(glow::TEXTURE_2D, Some(self.texture));
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MIN_FILTER,
                glow::LINEAR.cast_signed(),
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MAG_FILTER,
                glow::LINEAR.cast_signed(),
            );
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8.cast_signed(),
                width,
                height,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(None),
            );
            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.framebuffer));
            gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(self.texture),
                0,
            );
            let status = gl.check_framebuffer_status(glow::FRAMEBUFFER);
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            status == glow::FRAMEBUFFER_COMPLETE
        };
        if !complete {
            return Err("Cannot allocate the video surface".into());
        }
        self.size = (width, height);
        Ok(true)
    }

    fn render(&self, renderer: &RenderContext<'_>) -> libmpv2::Result<()> {
        let result = renderer.render::<Resolve>(
            self.framebuffer.0.get().cast_signed(),
            self.size.0,
            self.size.1,
            false,
        );
        // SAFETY: Return the current context to the window framebuffer
        // before egui composites the controls.
        unsafe { self.gl.bind_framebuffer(glow::FRAMEBUFFER, None) };
        result
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        // SAFETY: The UI owns this framebuffer until shutdown. Eframe
        // owns and frees the registered texture separately.
        unsafe { self.gl.delete_framebuffer(self.framebuffer) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_reads_yield_for_loads_and_video_seeks() {
        assert!(State::WaitingForStart.loading_or_seeking(false));
        assert!(State::Loading.loading_or_seeking(false));
        assert!(State::Video.loading_or_seeking(true));
        assert!(!State::Video.loading_or_seeking(false));
        assert!(!State::Idle.loading_or_seeking(false));
        assert!(!State::Image.loading_or_seeking(false));
        assert!(!State::Failed("Seek failed".into()).loading_or_seeking(true));
    }

    #[test]
    fn only_a_video_updates_playback_when_switching_files() {
        let mpv = engine().unwrap();
        assert_eq!(State::Video.playing(&mpv), Some(false));
        mpv.set_property("pause", false).unwrap();
        assert_eq!(State::Video.playing(&mpv), Some(true));
        for state in [State::Idle, State::Image, State::Failed("Invalid".into())] {
            assert_eq!(state.playing(&mpv), None);
        }
    }

    #[test]
    fn loading_always_starts_paused_until_the_file_is_identified() {
        let mpv = engine().unwrap();
        mpv.set_property("pause", false).unwrap();
        // A file can fail to decode, so wait for a video frame
        // before resuming playback.
        let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        State::open(&mpv, Some(&file)).unwrap();
        assert_eq!(mpv.get_property::<String>("pause").unwrap(), "yes");
    }

    #[test]
    fn a_stale_restart_cannot_make_the_next_file_reviewable() {
        let mpv = engine().unwrap();
        let mut state = State::WaitingForStart;
        state.receive(&mpv, Ok(Event::PlaybackRestart)).unwrap();
        assert!(state.loading());
        state
            .receive(&mpv, Ok(Event::EndFile(libmpv2::mpv_end_file_reason::Stop)))
            .unwrap();
        assert!(state.loading());
    }

    #[test]
    fn a_decoder_failure_does_not_leave_the_queue_waiting() {
        let mpv = engine().unwrap();
        let mut state = State::WaitingForStart;
        state.receive(&mpv, Ok(Event::StartFile)).unwrap();
        let error = libmpv2::Error::Raw(libmpv2::mpv_error::UnknownFormat);
        let reason = state.receive(&mpv, Err(error)).unwrap_err();
        assert_eq!(reason.to_string(), "Unsupported or damaged media");
    }

    #[test]
    fn folders_cannot_trigger_automatic_playback_of_their_contents() {
        let mpv = engine().unwrap();
        assert!(State::open(&mpv, Some(Path::new(env!("CARGO_MANIFEST_DIR")))).is_err());
    }
}
