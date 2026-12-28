//! Render a single frame on the thumbnail worker without OpenGL.

use std::path::Path;
use std::ptr;
use std::time::{Duration, Instant};

use eframe::egui::ColorImage;
use libmpv2::Mpv;
use libmpv2_sys as ffi;
use libmpv2_sys::mpv_render_param as Param;

use super::{Error, State, engine};
use crate::identity::Observation;

// PERF: A page of 32 previews occupies about 7 MiB at this size.
const WIDTH: usize = 320;
const HEIGHT: usize = 180;

pub struct Decoder {
    mpv: Mpv,
    context: *mut ffi::mpv_render_context,
    pixels: Vec<u32>,
}

impl Decoder {
    pub fn new() -> Result<Self, Error> {
        let mpv = engine()?;
        // Never open the audio device or burn subtitles into a preview.
        mpv.set_property("aid", "no")?;
        mpv.set_property("sid", "no")?;
        // The software renderer can crop unrotated pixels with a
        // rotated rectangle and abort the process on a quarter turn.
        // Disable rotation before even the first loading frame.
        mpv.set_property("video-rotate", "no")?;
        let mut context = ptr::null_mut();
        let mut params = [
            Param {
                type_: ffi::mpv_render_param_type_MPV_RENDER_PARAM_API_TYPE,
                data: c"sw".as_ptr().cast_mut().cast(),
            },
            END,
        ];
        // SAFETY: The array is terminated and the API name is static.
        // This decoder owns both handles on one worker thread.
        let result = unsafe {
            ffi::mpv_render_context_create(&raw mut context, mpv.ctx.as_ptr(), params.as_mut_ptr())
        };
        if result < 0 {
            return Err("Software rendering unavailable".into());
        }
        Ok(Self {
            mpv,
            context,
            pixels: vec![0; WIDTH * HEIGHT],
        })
    }

    pub fn thumbnail(&mut self, file: &Observation) -> Result<ColorImage, Error> {
        let handle = file.open_verified()?;
        let image = self.capture(&file.path);
        // Release removable media even when the file failed to load.
        self.mpv.command("stop", &[])?;
        file.verify_open(&handle)?;
        image
    }

    fn capture(&mut self, path: &Path) -> Result<ColorImage, Error> {
        let mut state = State::open(&self.mpv, Some(path), None)?;
        // A broken file should not hold up the whole page.
        let deadline = Instant::now() + Duration::from_secs(5);
        while state.loading() {
            if Instant::now() >= deadline {
                return Err("Preview timed out".into());
            }
            // PERF: Service render requests during loading. Waiting
            // for playback to restart first stalls each frame until
            // the decoder gives up waiting for its renderer.
            if let Some(event) = self.mpv.wait_event(0.005) {
                state.receive(&self.mpv, event)?;
            }
            // SAFETY: Only this thread uses the live render context.
            if unsafe { ffi::mpv_render_context_update(self.context) } != 0 {
                self.render(0)?;
            }
        }
        // Decoder metadata retains the original clockwise rotation
        // even when the video output has rotation disabled.
        let rotation = self
            .mpv
            .get_property::<i64>("video-dec-params/rotate")
            .unwrap_or(0)
            .rem_euclid(360);
        self.render(rotation)?;
        Ok(upright(&self.pixels, rotation))
    }

    fn render(&mut self, rotation: i64) -> Result<(), Error> {
        // Fit the unrotated frame into the transposed target so the
        // final thumbnail has the right aspect ratio and letterbox.
        let (width, height) = match rotation {
            90 | 270 => (HEIGHT, WIDTH),
            _ => (WIDTH, HEIGHT),
        };
        let mut size = [i32::try_from(width)?, i32::try_from(height)?];
        let mut stride = width * size_of::<u32>();
        let mut params = [
            Param {
                type_: ffi::mpv_render_param_type_MPV_RENDER_PARAM_SW_SIZE,
                data: size.as_mut_ptr().cast(),
            },
            Param {
                type_: ffi::mpv_render_param_type_MPV_RENDER_PARAM_SW_FORMAT,
                data: c"rgb0".as_ptr().cast_mut().cast(),
            },
            Param {
                type_: ffi::mpv_render_param_type_MPV_RENDER_PARAM_SW_STRIDE,
                data: (&raw mut stride).cast(),
            },
            Param {
                type_: ffi::mpv_render_param_type_MPV_RENDER_PARAM_SW_POINTER,
                data: self.pixels.as_mut_ptr().cast(),
            },
            END,
        ];
        // SAFETY: All parameters live through this synchronous call.
        // Both orientations fit the same aligned buffer of exactly
        // stride times height bytes, including the final row.
        if unsafe { ffi::mpv_render_context_render(self.context, params.as_mut_ptr()) } < 0 {
            return Err("Could not render a preview".into());
        }
        Ok(())
    }
}

/// Convert padded RGB to an upright preview in one pass. For a
/// clockwise quarter turn the first pixel lands at the top right.
fn upright(pixels: &[u32], rotation: i64) -> ColorImage {
    let mut image = ColorImage::filled([WIDTH, HEIGHT], eframe::egui::Color32::BLACK);
    for (index, color) in image.pixels_mut().iter_mut().enumerate() {
        let source = match rotation {
            90 => (WIDTH - 1 - index % WIDTH) * HEIGHT + index / WIDTH,
            180 => pixels.len() - 1 - index,
            270 => (index % WIDTH) * HEIGHT + (HEIGHT - 1 - index / WIDTH),
            _ => index,
        };
        // The fourth byte of rgb0 is padding, not alpha.
        let [r, g, b, _] = pixels[source].to_ne_bytes();
        *color = eframe::egui::Color32::from_rgb(r, g, b);
    }
    image
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: Free the sole context before dropping its mpv core.
        unsafe { ffi::mpv_render_context_free(self.context) };
    }
}

const END: Param = Param {
    type_: ffi::mpv_render_param_type_MPV_RENDER_PARAM_INVALID,
    data: ptr::null_mut(),
};

#[cfg(test)]
mod tests {
    use std::fs;

    use crate::player::image::View;
    use eframe::egui;

    use super::*;
    use crate::test_support::Fixture;

    #[test]
    fn a_rotated_movie_is_upright_and_does_not_rotate_the_next_thumbnail() {
        let dir = Fixture::new();
        let movie = dir.0.join("rotated.mov");
        // A 32x16 PNG frame in a MOV container. The left half is
        // red and the right half blue. A 90° counterclockwise
        // display matrix puts blue above red with bars on the sides.
        fs::write(&movie, include_bytes!("testdata/rotated.mov")).unwrap();
        let mut decoder = Decoder::new().unwrap();
        let image = decoder
            .thumbnail(&Observation::read(&movie).unwrap())
            .unwrap();
        assert_eq!(image.resolution(), [WIDTH, HEIGHT]);
        assert!(image[(WIDTH / 2, HEIGHT / 4)].b() > 230);
        assert!(image[(WIDTH / 2, 3 * HEIGHT / 4)].r() > 230);
        assert_eq!(image[(WIDTH / 4, HEIGHT / 4)], egui::Color32::BLACK);

        let photo = dir.0.join("ordinary.ppm");
        let mut green = b"P6\n16 9\n255\n".to_vec();
        green.extend([0, 255, 0].repeat(16 * 9));
        fs::write(&photo, green).unwrap();
        let next = decoder
            .thumbnail(&Observation::read(&photo).unwrap())
            .unwrap();
        assert!(next[(WIDTH / 4, HEIGHT / 4)].g() > 230);
    }

    #[test]
    fn rotated_thumbnails_map_the_original_top_left_to_the_correct_corner() {
        let mut pixels = vec![0; WIDTH * HEIGHT];
        pixels[0] = u32::from_ne_bytes([255, 0, 0, 0]);
        for (rotation, corner) in [
            (0, (0, 0)),
            (90, (WIDTH - 1, 0)),
            (180, (WIDTH - 1, HEIGHT - 1)),
            (270, (0, HEIGHT - 1)),
        ] {
            let image = upright(&pixels, rotation);
            assert_eq!(image[corner], egui::Color32::RED);
        }
    }

    #[test]
    fn image_zoom_shows_the_selected_quadrant_then_resets_for_the_next_file() {
        let dir = Fixture::new();
        let photo = dir.0.join("quadrants.ppm");
        let mut bytes = b"P6\n640 360\n255\n".to_vec();
        for y in 0..360 {
            for x in 0..640 {
                bytes.extend(if x >= 320 && y >= 180 {
                    [0, 0, 255]
                } else {
                    [255, 0, 0]
                });
            }
        }
        fs::write(&photo, bytes).unwrap();
        let mut decoder = Decoder::new().unwrap();
        let fit = decoder.capture(&photo).unwrap();
        let sample = (WIDTH / 4, HEIGHT / 4);
        assert!(fit[sample].r() > 230);
        let mut view = View::from_image(&decoder.mpv).unwrap();
        let context = egui::Context::default();
        for events in [
            vec![],
            vec![
                egui::Event::PointerMoved(egui::pos2(300.0, 160.0)),
                egui::Event::Zoom(2.0),
            ],
        ] {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(320.0, 180.0),
                )),
                events,
                ..Default::default()
            };
            context
                .run_ui(input, |ui| {
                    view.show(ui, ui.max_rect(), true);
                })
                .drop_without_applying_deltas();
        }
        view.apply(&decoder.mpv).unwrap();
        // The paused frame must update without reloading the file.
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            assert!(
                Instant::now() < deadline,
                "Zoom never reached the blue quadrant"
            );
            decoder.mpv.wait_event(0.005);
            // SAFETY: This test exclusively owns the live decoder.
            if unsafe { ffi::mpv_render_context_update(decoder.context) } != 0 {
                decoder.render(0).unwrap();
                let pixel = decoder.pixels[sample.1 * WIDTH + sample.0].to_ne_bytes();
                if pixel[2] > 230 {
                    break;
                }
            }
        }
        view.reset(&decoder.mpv).unwrap();
        assert!(decoder.capture(&photo).unwrap()[sample].r() > 230);
    }

    #[test]
    fn captures_video_and_stills_while_another_player_advances() {
        let dir = Fixture::new();
        let path = dir.0.join("video.y4m");
        let mut video = b"YUV4MPEG2 W64 H36 F25:1 Ip A1:1 C420jpeg\n".to_vec();
        for _ in 0..250 {
            video.extend_from_slice(b"FRAME\n");
            video.extend_from_slice(&[180; 2304]);
            video.extend_from_slice(&[128; 1152]);
        }
        fs::write(&path, video).unwrap();
        let photo = dir.0.join("photo.ppm");
        let mut red = b"P6\n16 16\n255\n".to_vec();
        red.extend([255, 0, 0].repeat(256));
        fs::write(&photo, red).unwrap();

        let review = engine().unwrap();
        review.set_property("vo", "null").unwrap();
        review.set_property("aid", "no").unwrap();
        let mut state = State::open(&review, Some(&path), None).unwrap();
        while state.loading() {
            state
                .receive(&review, review.wait_event(5.0).unwrap())
                .unwrap();
        }
        review.set_property("pause", false).unwrap();
        let mut decoder = Decoder::new().unwrap();
        let frame = decoder
            .thumbnail(&Observation::read(&path).unwrap())
            .unwrap();
        assert_eq!(frame.resolution(), [WIDTH, HEIGHT]);
        let gray = frame[(WIDTH / 2, HEIGHT / 2)];
        assert!(gray.r() > 150 && gray.g() > 150 && gray.b() > 150);
        let still = decoder
            .thumbnail(&Observation::read(&photo).unwrap())
            .unwrap();
        let red = still[(WIDTH / 2, HEIGHT / 2)];
        assert!(red.r() > 230 && red.g() < 20 && red.b() < 20 && red.a() == 255);
        assert_eq!(state.playing(&review), Some(true));
        assert_eq!(
            review.get_property::<String>("path").unwrap(),
            path.to_str().unwrap()
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        while review.get_property::<f64>("time-pos").unwrap() == 0.0 {
            assert!(Instant::now() < deadline);
            review.wait_event(0.02);
        }
    }

    #[test]
    fn a_broken_preview_does_not_prevent_decoding_the_next_file() {
        let dir = Fixture::new();
        let broken = dir.0.join("unknown.mp4");
        fs::write(&broken, b"broken file").unwrap();
        let photo = dir.0.join("green.ppm");
        let mut green = b"P6\n16 16\n255\n".to_vec();
        green.extend([0, 255, 0].repeat(256));
        fs::write(&photo, green).unwrap();
        let mut decoder = Decoder::new().unwrap();
        assert!(
            decoder
                .thumbnail(&Observation::read(&broken).unwrap())
                .is_err()
        );
        let image = decoder
            .thumbnail(&Observation::read(&photo).unwrap())
            .unwrap();
        assert!(image[(WIDTH / 2, HEIGHT / 2)].g() > 230);
    }

    #[test]
    fn a_replacement_does_not_get_a_preview_under_the_previous_revision() {
        let dir = Fixture::new();
        let path = dir.0.join("photo.ppm");
        fs::write(&path, b"old").unwrap();
        let previous = Observation::read(&path).unwrap();
        fs::write(path, b"P6\n1 1\n255\n\xff\0\0").unwrap();
        assert!(Decoder::new().unwrap().thumbnail(&previous).is_err());
    }
}
