//! Open the requested file or reveal it in the system file manager.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use eframe::egui;

use crate::identity::Observation;

#[cfg(any(target_os = "linux", all(test, target_os = "macos")))]
mod linux;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::shell_path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Open,
    Reveal,
}

pub struct Launcher {
    pub error: Option<String>,
    pending: bool,
    events: Receiver<Event>,
    sender: Sender<Event>,
}

enum Event {
    Submitted,
    Failed(String),
}

pub struct Request {
    pub path: PathBuf,
    action: Action,
    sender: Sender<Event>,
    context: egui::Context,
}

impl Launcher {
    pub fn new() -> Self {
        let (sender, events) = mpsc::channel();
        Self {
            error: None,
            pending: false,
            events,
            sender,
        }
    }

    pub const fn pending(&self) -> bool {
        self.pending
    }

    pub fn request(
        &mut self,
        context: &egui::Context,
        action: Action,
        path: &Path,
    ) -> Option<Request> {
        if self.pending {
            return None;
        }
        self.pending = true;
        self.error = None;
        Some(Request {
            path: path.to_path_buf(),
            action,
            sender: self.sender.clone(),
            context: context.clone(),
        })
    }

    pub fn poll(&mut self) {
        while let Ok(event) = self.events.try_recv() {
            match event {
                Event::Submitted => self.pending = false,
                Event::Failed(error) => self.error = Some(error),
            }
        }
    }
}

impl Request {
    pub fn start(self, expected: Option<Observation>) {
        thread::spawn(move || {
            let result = check_target(&self.path, expected.as_ref())
                .and_then(|()| dispatch(self.action, &self.path));
            self.finish(result);
        });
    }

    pub fn reject(self, error: impl std::fmt::Display) {
        self.finish(Err(io::Error::other(error.to_string())));
    }

    fn finish(self, result: io::Result<Option<Child>>) {
        // Some desktop helpers wait for the viewer to exit. Release
        // the next request as soon as the system accepts this one.
        let _ = self.sender.send(Event::Submitted);
        self.context.request_repaint();
        if let Err(error) = result.and_then(wait_for_helper) {
            let message = format!(
                "{} · {} · {error}",
                self.action.label(),
                self.path.display()
            );
            let _ = self.sender.send(Event::Failed(message));
            self.context.request_repaint();
        }
    }
}

impl Action {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Open => "Open externally",
            Self::Reveal if cfg!(target_os = "macos") => "Show in Finder",
            Self::Reveal => "Show in folder",
        }
    }
}

fn check_target(path: &Path, expected: Option<&Observation>) -> io::Result<()> {
    // SECURITY: Pass only absolute paths as native arguments.
    if !path.is_absolute() {
        return Err(io::Error::other("Expected an absolute file path."));
    }
    if let Some(expected) = expected {
        if !Observation::read(path).is_ok_and(|now| now == *expected) {
            return Err(io::Error::other(
                "File changed or unavailable. Refresh to try again.",
            ));
        }
    } else if !path.metadata()?.is_file() {
        return Err(io::Error::other("Expected a file."));
    }
    Ok(())
}

fn dispatch(action: Action, path: &Path) -> io::Result<Option<Child>> {
    #[cfg(target_os = "macos")]
    return mac_command(action, path).spawn().map(Some);
    #[cfg(target_os = "linux")]
    return linux::dispatch(action, path, "gdbus", "xdg-open");
    #[cfg(windows)]
    windows::dispatch(action, path).map(|()| None)
}

#[cfg(target_os = "macos")]
fn mac_command(action: Action, path: &Path) -> std::process::Command {
    let mut command = std::process::Command::new("/usr/bin/open");
    if action == Action::Reveal {
        command.arg("-R");
    }
    command.arg(path);
    command
}

fn wait_for_helper(child: Option<Child>) -> io::Result<()> {
    if let Some(mut child) = child {
        let status = child.wait()?;
        if !status.success() {
            return Err(io::Error::other(format!(
                "The system helper failed ({status})."
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::test_support::Fixture;

    #[test]
    fn temporary_review_requires_an_existing_absolute_file() {
        let dir = Fixture::new();
        let file = dir.0.join("clip.mp4");
        assert!(check_target(&file, None).is_err());
        assert!(check_target(&dir.0, None).is_err());
        assert!(check_target(Path::new("Cargo.toml"), None).is_err());
        fs::write(&file, b"video").unwrap();
        check_target(&file, None).unwrap();
    }

    #[test]
    fn dispatch_rechecks_the_observation_after_leaving_the_catalog() {
        let dir = Fixture::new();
        let file = dir.0.join("clip.mp4");
        fs::write(&file, b"video").unwrap();
        let original = Observation::read(&file).unwrap();
        check_target(&file, Some(&original)).unwrap();
        fs::rename(&file, dir.0.join("old.mp4")).unwrap();
        fs::write(&file, b"replacement").unwrap();
        let error = check_target(&file, Some(&original)).unwrap_err();
        assert!(error.to_string().contains("Refresh"));
        assert_eq!(fs::read(&file).unwrap(), b"replacement");
    }

    #[test]
    fn a_failed_request_names_its_own_file_and_allows_retry() {
        let context = egui::Context::default();
        let mut launcher = Launcher::new();
        let path = Path::new("Trip/photo.jpg");
        let request = launcher.request(&context, Action::Reveal, path).unwrap();
        assert!(launcher.request(&context, Action::Open, path).is_none());
        request.reject("offline");
        launcher.poll();
        let error = launcher.error.as_ref().unwrap();
        assert!(error.contains("Trip/photo.jpg") && error.contains("offline"));
        assert!(launcher.request(&context, Action::Reveal, path).is_some());
        assert!(launcher.error.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_late_helper_error_leaves_a_newer_request_pending() {
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        let context = egui::Context::default();
        let mut launcher = Launcher::new();
        let request = launcher
            .request(&context, Action::Open, Path::new("/video.mp4"))
            .unwrap();
        // Keep the first helper alive until the second request starts.
        let mut child = Command::new("/usr/bin/grep")
            .arg("no match")
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let helper = thread::spawn(move || request.finish(Ok(Some(child))));
        let deadline = Instant::now() + Duration::from_secs(3);
        while launcher.pending() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
            launcher.poll();
        }
        let _next = launcher
            .request(&context, Action::Reveal, Path::new("/still.jpg"))
            .unwrap();
        drop(input);
        helper.join().unwrap();
        launcher.poll();
        assert!(launcher.pending());
        let error = launcher.error.unwrap();
        assert!(error.contains("/video.mp4") && error.contains("failed"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn finder_and_open_receive_one_literal_path_argument() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let native = OsStr::from_bytes(b"/Photos/-L'\xc3\xa9t\xc3\xa9 #1; $(x) \xff.png");
        let open = mac_command(Action::Open, Path::new(native));
        assert_eq!(open.get_program(), "/usr/bin/open");
        assert_eq!(open.get_args().collect::<Vec<_>>(), [native]);
        let reveal = mac_command(Action::Reveal, Path::new(native));
        assert_eq!(
            reveal.get_args().collect::<Vec<_>>(),
            [OsStr::new("-R"), native]
        );
    }
}
