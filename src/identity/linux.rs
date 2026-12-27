use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::{self, Metadata};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

use super::{Volume, uncertain_key};

struct Mount {
    device: (u64, u64),
    point: PathBuf,
    filesystem_root: PathBuf,
}

pub(super) fn resolve(path: &Path, metadata: &Metadata) -> Option<Volume> {
    let mountinfo = fs::read("/proc/self/mountinfo").ok()?;
    let mounts: Vec<_> = mountinfo
        .split(|byte| *byte == b'\n')
        .filter_map(parse_mount)
        .collect();
    let device = metadata.dev();
    let mount = mounts
        .iter()
        .filter(|mount| path.starts_with(&mount.point))
        .max_by_key(|mount| mount.point.components().count())?;
    if mount.device != device_numbers(device) {
        return None;
    }
    let nested_mounts: HashSet<_> = mounts
        .iter()
        .filter(|nested| nested.point != mount.point && nested.point.starts_with(&mount.point))
        .map(|nested| nested.point.clone())
        .collect();
    let uuid = filesystem_uuid(device);
    Some(Volume {
        key: uuid.as_ref().map_or_else(
            || uncertain_key(&mount.point, device),
            |uuid| format!("linux:{uuid}"),
        ),
        root: mount.point.clone(),
        reliable: uuid.is_some(),
        device,
        filesystem_root: mount.filesystem_root.clone(),
        nested_mounts,
    })
}

fn parse_mount(line: &[u8]) -> Option<Mount> {
    let mut fields = line.split(|byte| *byte == b' ');
    let (major, minor) = std::str::from_utf8(fields.nth(2)?).ok()?.split_once(':')?;
    let filesystem_root = mount_path(fields.next()?)?;
    let point = mount_path(fields.next()?)?;
    Some(Mount {
        device: (major.parse().ok()?, minor.parse().ok()?),
        filesystem_root: filesystem_root.strip_prefix("/").ok()?.to_path_buf(),
        point,
    })
}

fn mount_path(field: &[u8]) -> Option<PathBuf> {
    let mut bytes = Vec::with_capacity(field.len());
    let mut characters = field.iter().copied();
    while let Some(byte) = characters.next() {
        if byte == b'\\' {
            // Mountinfo escapes space, backslash, tab and newline.
            let mut octal = 0u8;
            for _ in 0..3 {
                let digit = characters.next()?.checked_sub(b'0')?;
                if digit > 7 {
                    return None;
                }
                octal = octal.checked_mul(8)?.checked_add(digit)?;
            }
            bytes.push(octal);
        } else {
            bytes.push(byte);
        }
    }
    Some(OsString::from_vec(bytes).into())
}

fn filesystem_uuid(device: u64) -> Option<String> {
    let mut matches = fs::read_dir("/dev/disk/by-uuid")
        .ok()?
        .filter_map(Result::ok)
        .filter(|entry| {
            fs::metadata(entry.path()).is_ok_and(|metadata| {
                metadata.file_type().is_block_device() && metadata.rdev() == device
            })
        });
    let candidate = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    candidate.file_name().into_string().ok()
}

fn device_numbers(device: u64) -> (u64, u64) {
    // Linux packs the major and minor numbers in disjoint bit ranges.
    let major = ((device & 0x0000_0000_000f_ff00) >> 8) | ((device & 0xffff_f000_0000_0000) >> 32);
    let minor = (device & 0x0000_0000_0000_00ff) | ((device & 0x0000_0fff_fff0_0000) >> 12);
    (major, minor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mountinfo_preserves_bind_location_and_escaped_path() {
        let mount =
            parse_mount(br"17 9 8:1 /Photos\0402026 /media/a\134b rw - ext4 /dev/sda1 rw").unwrap();
        assert_eq!(mount.point, Path::new("/media/a\\b"));
        assert_eq!(mount.filesystem_root, Path::new("Photos 2026"));
        assert_eq!(mount.device, (8, 1));
    }
}
