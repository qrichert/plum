use std::fmt::Write as _;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};

use super::Action;

pub(super) fn dispatch(
    action: Action,
    path: &Path,
    gdbus: &str,
    opener: &str,
) -> io::Result<Option<Child>> {
    let target = match action {
        Action::Open => path,
        Action::Reveal => {
            if show_item(gdbus, path).status().is_ok_and(|s| s.success()) {
                return Ok(None);
            }
            // Desktops without FileManager1 can still show the folder.
            path.parent()
                .ok_or_else(|| io::Error::other("No parent folder."))?
        }
    };
    Command::new(opener).arg(target).spawn().map(Some)
}

fn show_item(gdbus: &str, path: &Path) -> Command {
    // SECURITY: The argument is a GVariant array of file URIs. Encode
    // raw path bytes so quotes and delimiters stay inside one URI.
    let mut items = String::from("['file://");
    for &byte in path.as_os_str().as_bytes() {
        match byte {
            b'/' | b'-' | b'_' | b'.' | b'~' | b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' => {
                items.push(char::from(byte));
            }
            _ => write!(items, "%{byte:02X}").expect("writing to a string cannot fail"),
        }
    }
    items.push_str("']");
    let mut command = Command::new(gdbus);
    command
        .args([
            "call",
            "--session",
            "--dest",
            "org.freedesktop.FileManager1",
            "--object-path",
            "/org/freedesktop/FileManager1",
            "--method",
            "org.freedesktop.FileManager1.ShowItems",
            // Bound the wait for an unresponsive file manager.
            "--timeout",
            "5",
            &items,
            "",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::test_support::Fixture;

    #[test]
    fn reveal_escapes_native_bytes_and_variant_delimiters() {
        let path = Path::new(OsStr::from_bytes(
            b"/Trip/-L'\xc3\xa9t\xc3\xa9 #1%?],\xff.png",
        ));
        let command = show_item("gdbus", path);
        let args = command.get_args().collect::<Vec<_>>();
        assert_eq!(
            args[args.len() - 2],
            "['file:///Trip/-L%27%C3%A9t%C3%A9%20%231%25%3F%5D%2C%FF.png']"
        );
        assert_eq!(args.last().unwrap(), &"");
    }

    #[test]
    fn a_successful_reveal_does_not_open_a_second_window() {
        let path = Path::new("/folder/file.jpg");
        let child = dispatch(Action::Reveal, path, "/usr/bin/true", "/missing").unwrap();
        assert!(child.is_none());
    }

    #[test]
    fn a_missing_default_handler_is_reported() {
        let dir = Fixture::new();
        let missing = dir.0.join("missing");
        let error = dispatch(
            Action::Open,
            &missing,
            "/usr/bin/true",
            missing.to_str().unwrap(),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn only_a_failed_reveal_falls_back_to_the_parent() {
        let dir = Fixture::new();
        let helper = dir.0.join("opener");
        fs::write(
            &helper,
            r#"#!/bin/sh
[ "$#" = 1 ] || exit 1
printf "%s" "$1" > "$0.result"
"#,
        )
        .unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
        let file = Path::new("/Photos d'été/-$clip.jpg");
        for (action, bus, expected) in [
            (Action::Open, "/usr/bin/false", file),
            (Action::Reveal, "/usr/bin/false", file.parent().unwrap()),
            (Action::Reveal, "/missing", file.parent().unwrap()),
        ] {
            let mut child = dispatch(action, file, bus, helper.to_str().unwrap())
                .unwrap()
                .unwrap();
            assert!(child.wait().unwrap().success());
            assert_eq!(
                fs::read(helper.with_extension("result")).unwrap(),
                expected.as_os_str().as_bytes()
            );
        }
    }
}
