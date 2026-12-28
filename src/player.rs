//! Play a single local file on the window's OpenGL context.

mod image;
pub mod thumbnail;

use std::collections::HashMap;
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
    image: Option<image::View>,
    pub state: State,
    playheads: Playheads,
    seeks: Seeks,
    transport: Option<Transport>,
    resume_video: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Transport {
    pub paused: bool,
    pub muted: bool,
    pub volume: f64,
    pub speed: f64,
    pub duration: Option<f64>,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PreviewId {
    Library { id: i64, revision: i64 },
    Argument(usize),
}

#[derive(Default)]
struct Playheads {
    current: Option<PreviewId>,
    saved: HashMap<PreviewId, f64>,
}

#[derive(Default)]
enum Seeks {
    #[default]
    Idle,
    Decoding(Seek),
    // Only the latest destination matters when the decoder is busy.
    Queued(Seek),
    // The pointer still owns the clock after a keyframe arrives.
    Holding {
        seconds: f64,
        origin: Option<f64>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Seek {
    Exact(f64),
    Preview { seconds: f64, origin: Option<f64> },
}

#[derive(Debug)]
pub enum State {
    Idle,
    WaitingForStart(Option<f64>),
    Loading(Option<f64>),
    Image,
    Video,
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Playback {
    Toggle,
    Mute,
    NextFrame,
    PreviousFrame,
    Seek(i32),
    Jump(f64),
    Preview(f64),
    Volume(f64),
    Speed(f64),
}

impl<'a> Player<'a> {
    pub fn new(mpv: &'a Mpv, creation: &eframe::CreationContext<'_>) -> Result<Self, Error> {
        let resolve = creation
            .get_proc_address
            .clone()
            .ok_or("OpenGL is unavailable")?;
        let mut renderer = mpv.create_render_context([
            RenderParam::ApiType(RenderParamApiType::OpenGl),
            RenderParam::InitParams(OpenGLInitParams {
                get_proc_address: resolve_symbol,
                ctx: resolve,
            }),
        ])?;
        // A stepped frame may arrive after the paused UI stops
        // polling. Let the renderer wake it when the frame is ready.
        let context = creation.egui_ctx.clone();
        renderer.set_update_callback(move || context.request_repaint());
        Ok(Self {
            mpv,
            renderer,
            target: None,
            image: None,
            state: State::Idle,
            playheads: Playheads::default(),
            seeks: Seeks::Idle,
            transport: None,
            resume_video: false,
        })
    }

    pub fn open(&mut self, preview: Option<(PreviewId, &Path)>) {
        // Loading pauses mpv. Photos and failed previews must not
        // overwrite the last video's playback state.
        let outgoing = self.state.playing(self.mpv).and_then(|playing| {
            self.resume_video = playing;
            self.seeks.committed(self.number("time-pos"))
        });
        let start = self.playheads.switch(preview.map(|(id, _)| id), outgoing);
        self.seeks = Seeks::Idle;
        self.transport = None;
        // mpv keeps its crop across files, including videos.
        if let Some(mut view) = self.image.take()
            && let Err(error) = view.reset(self.mpv)
        {
            eprintln!("Could not reset image zoom: {error}");
        }
        self.state = State::open(self.mpv, preview.map(|(_, path)| path), start)
            .unwrap_or_else(|error| State::Failed(error.to_string()));
    }

    pub fn restore_playhead(&mut self, id: PreviewId, seconds: f64) {
        if seconds.is_finite() && seconds > 0.0 {
            self.playheads.saved.insert(id, seconds);
        }
    }

    /// Leaving Review parks the current video in the session cache.
    /// A preview seek during a drag is never a committed position.
    pub fn committed_position(&self, id: PreviewId) -> Option<f64> {
        if self.playheads.current == Some(id) && matches!(self.state, State::Video) {
            self.seeks.committed(self.number("time-pos"))
        } else {
            self.playheads.saved.get(&id).copied()
        }
    }

    pub fn reset_session(&mut self) {
        self.open(None);
        self.playheads = Playheads::default();
        self.resume_video = false;
    }

    pub fn draw(&mut self, ui: &egui::Ui, frame: &mut eframe::Frame, rect: Rect) {
        if let Err(error) = self.paint(ui, frame, rect) {
            self.state = State::Failed(error.to_string());
        }
    }

    /// Sample only the video behind the visible playback controls.
    pub fn blurred_backdrop(
        &mut self,
        viewport: Rect,
        bounds: Rect,
        scale: f32,
    ) -> Option<TextureId> {
        let surface = self.target.as_mut()?;
        let backdrop = surface.backdrop.as_mut()?;
        if !viewport.contains_rect(bounds) {
            return None;
        }
        // The mpv texture is drawn with its first row at the top.
        // Round both edges like the viewport to stay inside the
        // framebuffer when the panel touches a fractional edge.
        let origin = ((bounds.min - viewport.min) * scale).round();
        let size = ((bounds.max - viewport.min) * scale).round() - origin;
        #[expect(clippy::cast_possible_truncation)]
        let (x, y, width, height) = (
            origin.x as i32,
            origin.y as i32,
            size.x as i32,
            size.y as i32,
        );
        // Magnify a mip level averaging about 16 points per texel.
        // The physical sample size follows the display scale.
        #[expect(clippy::cast_possible_truncation)]
        let level = (16.0 * scale).log2().round() as i32;
        let gl = &surface.gl;
        // SAFETY: Both textures belong to the current context. Only
        // the video is attached while we copy into the backdrop.
        // PERF: Keep the crop and all filtering on the GPU.
        unsafe {
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(surface.framebuffer));
            gl.bind_texture(glow::TEXTURE_2D, Some(backdrop.texture));
            let parameter = |key, value| gl.tex_parameter_i32(glow::TEXTURE_2D, key, value);
            parameter(glow::TEXTURE_BASE_LEVEL, 0);
            parameter(glow::TEXTURE_MAX_LEVEL, level);
            if backdrop.size == (width, height) {
                gl.copy_tex_sub_image_2d(glow::TEXTURE_2D, 0, 0, 0, x, y, width, height);
            } else {
                parameter(glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE.cast_signed());
                parameter(glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE.cast_signed());
                parameter(glow::TEXTURE_MIN_FILTER, glow::LINEAR.cast_signed());
                parameter(glow::TEXTURE_MAG_FILTER, glow::LINEAR.cast_signed());
                gl.copy_tex_image_2d(glow::TEXTURE_2D, 0, glow::RGBA8, x, y, width, height, 0);
                backdrop.size = (width, height);
            }
            gl.generate_mipmap(glow::TEXTURE_2D);
            parameter(glow::TEXTURE_BASE_LEVEL, level);
            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        }
        Some(backdrop.id)
    }

    pub fn image_controls(&mut self, ui: &mut egui::Ui, viewport: Rect, enabled: bool) {
        if self.image.is_none() {
            self.image = image::View::from_image(self.mpv).ok();
        }
        if let Some(view) = &mut self.image
            && view.show(ui, viewport, enabled)
            && let Err(error) = view.apply(self.mpv)
        {
            eprintln!("Could not change image zoom: {error}");
        }
    }

    pub const fn loading_or_seeking(&self) -> bool {
        self.state.loading_or_seeking(self.seeks.busy())
    }

    pub fn transport(&mut self) -> Transport {
        // PERF: During a seek mpv may be waiting for this UI thread
        // to render a frame. Even reading volume can then block for
        // its entire render timeout. Keep the last settings until
        // the final seek finishes. The clock follows its own target.
        if self.seeks.busy()
            && let Some(settings) = self.transport
        {
            return settings;
        }
        let settings = Transport {
            paused: self.paused(),
            muted: self.muted(),
            volume: self.number("volume").unwrap_or(100.0),
            speed: self.number("speed").unwrap_or(1.0),
            duration: self.number("duration"),
        };
        self.transport = Some(settings);
        settings
    }

    pub fn control(&mut self, action: Playback) -> libmpv2::Result<()> {
        match action {
            Playback::Toggle => self.seeks.toggle_playback(self.mpv),
            Playback::Mute => self.mpv.command("cycle", &["mute"]),
            Playback::NextFrame => self.seeks.step_frame(self.mpv, false),
            Playback::PreviousFrame => self.seeks.step_frame(self.mpv, true),
            Playback::Speed(rate) => self.mpv.set_property("speed", rate),
            Playback::Volume(volume) => {
                self.mpv.set_property("volume", volume)?;
                self.set_sound_enabled(true)
            }
            Playback::Seek(seconds) => {
                let position = self.seeks.target().map_or_else(
                    || self.mpv.get_property("time-pos"),
                    |seek| Ok(seek.seconds()),
                )?;
                let target = (position + f64::from(seconds)).max(0.0);
                let end = self.duration().unwrap_or(target);
                self.seek(Seek::Exact(target.min(end)))
            }
            Playback::Jump(percent) | Playback::Preview(percent) => {
                let duration = self.duration()?;
                let seconds = duration * (percent / 100.0).clamp(0.0, 1.0);
                if matches!(action, Playback::Preview(_)) {
                    let origin = self.seeks.committed(self.position());
                    self.seek(Seek::Preview { seconds, origin })
                } else {
                    self.seek(Seek::Exact(seconds))
                }
            }
        }
    }

    pub fn position(&self) -> Option<f64> {
        self.seeks
            .target()
            .map(Seek::seconds)
            .or_else(|| self.number("time-pos"))
    }

    pub fn previewing(&self) -> bool {
        matches!(self.seeks.target(), Some(Seek::Preview { .. }))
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
        self.mpv.get_property::<String>("mute").as_deref() != Ok("no")
    }

    /// Restoring the level must leave a muted library silent.
    pub fn restore_volume(&self, level: f64) -> libmpv2::Result<()> {
        self.mpv.set_property("volume", level.clamp(0.0, 100.0))
    }

    pub fn set_sound_enabled(&self, enabled: bool) -> libmpv2::Result<()> {
        self.mpv.set_property("mute", !enabled)
    }

    pub fn number(&self, property: &str) -> Option<f64> {
        self.mpv
            .get_property::<f64>(property)
            .ok()
            .filter(|v| v.is_finite())
    }

    fn duration(&self) -> libmpv2::Result<f64> {
        self.transport
            .and_then(|settings| settings.duration)
            .map_or_else(|| self.mpv.get_property("duration"), Ok)
    }

    fn seek(&mut self, seek: Seek) -> libmpv2::Result<()> {
        let command = self.seeks.request(seek);
        self.seeks.submit(self.mpv, command)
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
        let restarted = self.read_events()?;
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
        // A paused seek can finish after mpv stops advertising the
        // frame. Redraw it on restart before the UI goes idle.
        if resized || updated || restarted {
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

    fn read_events(&mut self) -> Result<bool, Error> {
        let mut restarted = false;
        while let Some(event) = self.mpv.wait_event(0.0) {
            match event {
                Ok(Event::PlaybackRestart) => restarted = true,
                Ok(Event::Seek) => restarted = false,
                Ok(Event::EndFile(_)) => self.seeks = Seeks::Idle,
                _ => {}
            }
            self.state.receive(self.mpv, event)?;
        }
        // Drain older restarts before submitting the release target.
        // A preview completion cannot also finish the exact seek.
        if restarted
            && self.seeks.busy()
            && self.mpv.get_property::<String>("seeking").as_deref() != Ok("yes")
        {
            let command = self.seeks.restart();
            if let Err(error) = self.seeks.submit(self.mpv, command) {
                eprintln!("Could not seek: {error}");
            }
        }
        Ok(restarted)
    }
}

impl Drop for Player<'_> {
    fn drop(&mut self) {
        // `libmpv2` drops the callback before freeing the renderer.
        // Detach its captured context while both are still alive.
        self.renderer.set_update_callback(|| {});
    }
}

impl Playheads {
    fn switch(&mut self, next: Option<PreviewId>, outgoing: Option<f64>) -> Option<f64> {
        if let (Some(id), Some(seconds)) = (self.current, outgoing)
            && seconds.is_finite()
            && seconds >= 0.0
        {
            if seconds == 0.0 {
                self.saved.remove(&id);
            } else {
                self.saved.insert(id, seconds);
            }
        }
        self.current = next;
        self.saved.get(&next?).copied()
    }
}

impl Seeks {
    const fn busy(&self) -> bool {
        matches!(self, Self::Decoding(_) | Self::Queued(_))
    }

    fn target(&self) -> Option<Seek> {
        match *self {
            Self::Idle => None,
            Self::Decoding(seek) | Self::Queued(seek) => Some(seek),
            Self::Holding { seconds, origin } => Some(Seek::Preview { seconds, origin }),
        }
    }

    fn committed(&self, reported: Option<f64>) -> Option<f64> {
        match self.target() {
            Some(Seek::Preview { origin, .. }) => origin,
            Some(Seek::Exact(seconds)) => Some(seconds),
            None => reported,
        }
    }

    fn toggle_playback(&mut self, mpv: &Mpv) -> libmpv2::Result<()> {
        // With `keep-open`, unpausing at EOF immediately pauses again.
        // Let any seek away from the last frame take precedence.
        if matches!(self, Self::Idle)
            && mpv.get_property::<String>("eof-reached").as_deref() == Ok("yes")
        {
            let command = self.request(Seek::Exact(0.0));
            self.submit(mpv, command)?;
            mpv.set_property("pause", false)
        } else {
            mpv.command("cycle", &["pause"])
        }
    }

    fn step_frame(&mut self, mpv: &Mpv, backward: bool) -> libmpv2::Result<()> {
        mpv.set_property("pause", true)?;
        // A queued scrub must not overwrite the newly stepped frame.
        *self = Self::Idle;
        let command = if backward {
            "frame-back-step"
        } else {
            "frame-step"
        };
        mpv.command(command, &[])
    }

    fn request(&mut self, seek: Seek) -> Option<Seek> {
        if self.busy() {
            *self = Self::Queued(seek);
            None
        } else {
            *self = Self::Decoding(seek);
            Some(seek)
        }
    }

    fn restart(&mut self) -> Option<Seek> {
        match *self {
            Self::Queued(seek) => {
                *self = Self::Decoding(seek);
                return Some(seek);
            }
            Self::Decoding(Seek::Preview { seconds, origin }) => {
                *self = Self::Holding { seconds, origin };
            }
            Self::Decoding(Seek::Exact(_)) => *self = Self::Idle,
            _ => {}
        }
        None
    }

    fn submit(&mut self, mpv: &Mpv, command: Option<Seek>) -> libmpv2::Result<()> {
        let Some(seek) = command else {
            return Ok(());
        };
        let mode = match seek {
            Seek::Exact(_) => "absolute+exact",
            Seek::Preview { .. } => "absolute+keyframes",
        };
        mpv.command("seek", &[&seek.seconds().to_string(), mode])
            .inspect_err(|_| *self = Self::Idle)
    }
}

impl Seek {
    fn seconds(self) -> f64 {
        match self {
            Self::Exact(seconds) | Self::Preview { seconds, .. } => seconds,
        }
    }
}

impl State {
    pub const fn loading(&self) -> bool {
        matches!(self, Self::WaitingForStart(_) | Self::Loading(_))
    }

    const fn loading_or_seeking(&self, seeking: bool) -> bool {
        self.loading() || (seeking && matches!(self, Self::Video))
    }

    fn playing(&self, mpv: &Mpv) -> Option<bool> {
        matches!(self, Self::Video)
            .then(|| mpv.get_property::<String>("pause").as_deref() == Ok("no"))
    }

    fn open(mpv: &Mpv, path: Option<&Path>, start: Option<f64>) -> Result<Self, Error> {
        mpv.set_property("pause", true)?;
        mpv.command("stop", &[])?;
        let Some(path) = path else {
            return Ok(Self::Idle);
        };
        if !path.is_file() {
            return Err("File unavailable".into());
        }
        let name = path.to_str().ok_or("Unsupported file name")?;
        if let Some(seconds) = start {
            // A per-file start prevents a flash of frame zero and
            // cannot leak into the next video. mpv 0.38 inserted
            // the playlist index before the options argument.
            let option = format!("start={seconds:.6}");
            if mpv
                .command("loadfile", &[name, "replace", "-1", &option])
                .or_else(|_| mpv.command("loadfile", &[name, "replace", &option]))
                .is_ok()
            {
                return Ok(Self::WaitingForStart(None));
            }
        }
        mpv.command("loadfile", &[name, "replace"])?;
        Ok(Self::WaitingForStart(start))
    }

    fn receive(&mut self, mpv: &Mpv, event: libmpv2::Result<Event<'_>>) -> Result<(), Error> {
        // File changes are serialized. Ignore the preceding file's
        // queued end and seek events until the next start arrives.
        if let Self::WaitingForStart(start) = *self {
            if matches!(event, Ok(Event::StartFile)) {
                *self = Self::Loading(start);
            }
            return Ok(());
        }
        match event.map_err(|error| {
            eprintln!("Decoder error: {error}");
            "Unsupported or damaged media"
        })? {
            Event::FileLoaded => {
                // Some builds reject both per-file option forms.
                // Seek once while paused and keep the video usable
                // even if the demuxer cannot restore the position.
                if let Self::Loading(start) = self
                    && let Some(seconds) = start.take()
                {
                    let _ = mpv.command("seek", &[&seconds.to_string(), "absolute+exact"]);
                }
            }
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

// PERF: Reuse the video texture. Reading frames back through
// system memory would put a full image copy on every repaint.
struct Surface {
    gl: Arc<glow::Context>,
    framebuffer: glow::Framebuffer,
    texture: glow::Texture,
    id: TextureId,
    size: (i32, i32),
    backdrop: Option<Backdrop>,
}

struct Backdrop {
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
            // OpenGL ES 2 lacks mip level selection, so use tint
            // alone there. Eframe owns both registered textures.
            let version = gl.version();
            let backdrop = if version.is_embedded && version.major < 3 {
                None
            } else {
                gl.create_texture().ok().map(|texture| Backdrop {
                    texture,
                    id: frame.register_native_glow_texture(texture),
                    size: (0, 0),
                })
            };
            Ok(Self {
                gl,
                framebuffer,
                texture,
                id,
                size: (0, 0),
                backdrop,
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
    use crate::test_support::Fixture;

    #[test]
    fn playheads_follow_revisions_and_survive_missing_readings_until_a_real_rewind() {
        let a = PreviewId::Library { id: 1, revision: 1 };
        let b = PreviewId::Library { id: 2, revision: 1 };
        let replacement = PreviewId::Library { id: 1, revision: 2 };
        let mut positions = Playheads::default();
        assert_eq!(positions.switch(Some(a), None), None);
        assert_eq!(positions.switch(Some(b), Some(14.5)), None);
        assert_eq!(positions.switch(Some(a), Some(2.0)), Some(14.5));
        assert_eq!(positions.switch(None, None), None);
        assert_eq!(positions.switch(Some(a), None), Some(14.5));
        assert_eq!(positions.switch(Some(replacement), Some(0.0)), None);
        assert_eq!(positions.switch(Some(b), None), Some(2.0));
        assert_eq!(positions.switch(Some(a), None), None);
        assert_eq!(Playheads::default().switch(Some(b), None), None);
    }

    #[test]
    fn a_preview_restart_submits_only_the_latest_release_and_keeps_its_target_visible() {
        let mut seeks = Seeks::default();
        let preview = |seconds| Seek::Preview {
            seconds,
            origin: Some(5.0),
        };
        assert_eq!(seeks.request(preview(20.0)), Some(preview(20.0)));
        assert_eq!(seeks.request(preview(25.0)), None);
        assert_eq!(seeks.committed(Some(16.0)), Some(5.0));
        assert_eq!(seeks.request(Seek::Exact(30.0)), None);
        assert_eq!(seeks.committed(Some(16.0)), Some(30.0));
        assert_eq!(seeks.restart(), Some(Seek::Exact(30.0)));
        assert!(seeks.busy());
        assert_eq!(seeks.target(), Some(Seek::Exact(30.0)));
        assert_eq!(seeks.restart(), None);
        assert!(!seeks.busy());
        assert_eq!(seeks.target(), None);
        assert_eq!(seeks.committed(Some(30.01)), Some(30.01));
    }

    #[test]
    fn a_settled_preview_keeps_the_handle_at_the_pointer_without_polling() {
        let mut seeks = Seeks::default();
        let preview = Seek::Preview {
            seconds: 12.0,
            origin: Some(2.0),
        };
        assert_eq!(seeks.request(preview), Some(preview));
        assert_eq!(seeks.restart(), None);
        assert!(!seeks.busy());
        assert_eq!(seeks.target(), Some(preview));
        assert_eq!(seeks.committed(Some(8.0)), Some(2.0));
        assert_eq!(seeks.request(Seek::Exact(12.0)), Some(Seek::Exact(12.0)));
        assert!(seeks.busy());
    }

    #[test]
    fn a_failed_seek_releases_the_clock_and_background_reads() {
        let mpv = engine().unwrap();
        let mut seeks = Seeks::default();
        let command = seeks.request(Seek::Exact(2.0));
        assert!(seeks.submit(&mpv, command).is_err());
        assert!(!seeks.busy());
        assert_eq!(seeks.target(), None);
    }

    #[test]
    fn sound_starts_muted_and_unmuting_does_not_play() {
        let mpv = engine().unwrap();
        assert_eq!(mpv.get_property::<String>("mute").unwrap(), "yes");
        mpv.command("cycle", &["mute"]).unwrap();
        assert_eq!(mpv.get_property::<String>("mute").unwrap(), "no");
        assert_eq!(State::Video.playing(&mpv), Some(false));
    }

    #[test]
    fn a_saved_start_applies_to_one_video_only_and_always_loads_paused() {
        let dir = Fixture::new();
        let file = test_video(&dir);
        let mpv = engine().unwrap();
        mpv.set_property("vo", "null").unwrap();
        for (start, expected) in [(Some(1.2), 1.2), (None, 0.0), (Some(1.999), 1.9)] {
            mpv.set_property("pause", false).unwrap();
            let mut state = State::open(&mpv, Some(&file), start).unwrap();
            while state.loading() {
                let event = mpv.wait_event(5.0).expect("Timed out waiting for a frame");
                state.receive(&mpv, event).unwrap();
            }
            assert!(matches!(state, State::Video));
            assert_eq!(state.playing(&mpv), Some(false));
            let actual = mpv.get_property::<f64>("time-pos").unwrap();
            assert!((actual - expected).abs() < 0.001, "{actual} != {expected}");
        }
    }

    #[test]
    fn frame_steps_pause_and_move_one_frame_in_each_direction() {
        let dir = Fixture::new();
        let file = test_video(&dir);
        let mpv = engine().unwrap();
        mpv.set_property("vo", "null").unwrap();
        let mut state = State::open(&mpv, Some(&file), Some(1.0)).unwrap();
        while state.loading() {
            let event = mpv.wait_event(5.0).expect("Timed out waiting for a frame");
            state.receive(&mpv, event).unwrap();
        }
        assert!(matches!(state, State::Video));
        let mut seeks = Seeks::default();
        for (backward, expected) in [(false, 1.1), (true, 1.0)] {
            seeks.step_frame(&mpv, backward).unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                let position = mpv.get_property::<f64>("time-pos").unwrap();
                if (position - expected).abs() < 0.001 && state.playing(&mpv) == Some(false) {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "{position} != {expected}"
                );
                let _ = mpv.wait_event(0.01);
            }
        }
        mpv.set_property("pause", false).unwrap();
        seeks.step_frame(&mpv, true).unwrap();
        assert_eq!(state.playing(&mpv), Some(false));
    }

    #[test]
    fn play_restarts_a_finished_video_only_on_request() {
        let dir = Fixture::new();
        let file = test_video(&dir);
        let mpv = engine().unwrap();
        mpv.set_property("vo", "null").unwrap();
        let mut state = State::open(&mpv, Some(&file), Some(1.7)).unwrap();
        while state.loading() {
            let event = mpv.wait_event(5.0).expect("Timed out opening video");
            state.receive(&mpv, event).unwrap();
        }
        let mut seeks = Seeks::default();
        seeks.toggle_playback(&mpv).unwrap();
        assert!(mpv.get_property::<f64>("time-pos").unwrap() >= 1.6);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while state.playing(&mpv) != Some(false) {
            assert!(std::time::Instant::now() < deadline, "Expected EOF pause");
            let _ = mpv.wait_event(0.01);
        }
        assert!(mpv.get_property::<f64>("time-pos").unwrap() >= 1.8);
        seeks.toggle_playback(&mpv).unwrap();
        loop {
            if matches!(
                mpv.wait_event(5.0).expect("Replay timed out"),
                Ok(Event::PlaybackRestart)
            ) {
                break;
            }
        }
        assert_eq!(state.playing(&mpv), Some(true));
        assert!(mpv.get_property::<f64>("time-pos").unwrap() < 1.0);
        seeks.toggle_playback(&mpv).unwrap();
        assert_eq!(state.playing(&mpv), Some(false));
    }

    fn test_video(dir: &Fixture) -> std::path::PathBuf {
        let file = dir.0.join("video.y4m");
        // Two seconds of uncompressed frames need no external encoder.
        let mut video = b"YUV4MPEG2 W16 H16 F10:1 Ip A1:1 C420jpeg\n".to_vec();
        for frame in 0..20 {
            video.extend_from_slice(b"FRAME\n");
            video.extend_from_slice(&[frame; 384]);
        }
        std::fs::write(&file, video).unwrap();
        file
    }

    #[test]
    fn background_reads_yield_for_loads_and_video_seeks() {
        assert!(State::WaitingForStart(None).loading_or_seeking(false));
        assert!(State::Loading(None).loading_or_seeking(false));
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
        State::open(&mpv, Some(&file), None).unwrap();
        assert_eq!(mpv.get_property::<String>("pause").unwrap(), "yes");
    }

    #[test]
    fn a_stale_restart_cannot_make_the_next_file_reviewable() {
        let mpv = engine().unwrap();
        let mut state = State::WaitingForStart(None);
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
        let mut state = State::WaitingForStart(None);
        state.receive(&mpv, Ok(Event::StartFile)).unwrap();
        let error = libmpv2::Error::Raw(libmpv2::mpv_error::UnknownFormat);
        let reason = state.receive(&mpv, Err(error)).unwrap_err();
        assert_eq!(reason.to_string(), "Unsupported or damaged media");
    }

    #[test]
    fn folders_cannot_trigger_automatic_playback_of_their_contents() {
        let mpv = engine().unwrap();
        assert!(State::open(&mpv, Some(Path::new(env!("CARGO_MANIFEST_DIR"))), None).is_err());
    }
}
