//! A volume's files as a tar stream, and back (#2115).
//!
//! The `tar` crate's `append_dir_all` gets most of a volume right once it's
//! told not to follow symlinks (#2917), but it writes every name of a
//! hardlinked file as a separate copy, and it fails the whole archive on a
//! socket. A database's data directory can hold both. So the walk is ours:
//! it keeps ownership, modes, modification times, symlinks, hardlinks and
//! sparse files, and it leaves out sockets, FIFOs and device nodes, which
//! mean nothing without the process or the host that made them (and the
//! crate would unpack a FIFO as an empty regular file).
//! Extended attributes and ACLs aren't kept either: the crate can read them
//! back from an archive but can't write them into one. [`KEPT`] and
//! [`DROPPED`] say so, and every manifest repeats them.
//!
//! Unpacking is the crate's, with one addition: the volume's root. The
//! crate skips a `./` entry, so the root's owner and mode, which the
//! hand-over to the container user set, are applied here at the end.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

/// A property of a file that an archive either keeps or drops.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileProperty {
    Ownership,
    Modes,
    ModificationTimes,
    Symlinks,
    Hardlinks,
    SparseFiles,
    Fifos,
    ExtendedAttributes,
    Acls,
    Sockets,
    DeviceNodes,
}

/// What this release's archives keep.
pub const KEPT: &[FileProperty] = &[
    FileProperty::Ownership,
    FileProperty::Modes,
    FileProperty::ModificationTimes,
    FileProperty::Symlinks,
    FileProperty::Hardlinks,
    FileProperty::SparseFiles,
];

/// What this release's archives leave out.
pub const DROPPED: &[FileProperty] = &[
    FileProperty::ExtendedAttributes,
    FileProperty::Acls,
    FileProperty::Sockets,
    FileProperty::Fifos,
    FileProperty::DeviceNodes,
];

/// What one walk wrote.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TreeStats {
    pub entries: u64,
    pub hardlinks: u64,
    /// Sockets, FIFOs and device nodes left out.
    pub skipped: u64,
}

/// Append everything under `root` to `builder`, the root itself as `./`.
///
/// Never follows a symlink: `root` is a read-only snapshot of a volume a
/// workload wrote, and Bun reads it as root.
pub fn append_tree<W: Write>(builder: &mut tar::Builder<W>, root: &Path) -> io::Result<TreeStats> {
    builder.follow_symlinks(false);
    let mut stats = TreeStats::default();
    // (device, inode) of each multiply-linked file already written, and
    // the name it was written under.
    let mut linked: HashMap<(u64, u64), PathBuf> = HashMap::new();

    let metadata = std::fs::symlink_metadata(root)?;
    if !metadata.is_dir() {
        return Err(io::Error::other(format!(
            "{} is not a directory",
            root.display()
        )));
    }
    append_metadata_only(
        builder,
        Path::new("."),
        &metadata,
        tar::EntryType::Directory,
    )?;
    stats.entries += 1;

    // Depth first, each directory's entries in name order, so the same
    // tree always gives the same stream.
    let mut pending = vec![PathBuf::new()];
    while let Some(directory) = pending.pop() {
        let mut names: Vec<_> = std::fs::read_dir(root.join(&directory))?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<io::Result<_>>()?;
        names.sort();
        let mut subdirectories = Vec::new();
        for name in names {
            let relative = directory.join(&name);
            let path = root.join(&relative);
            let metadata = std::fs::symlink_metadata(&path)?;
            let kind = metadata.file_type();
            if kind.is_dir() {
                append_metadata_only(builder, &relative, &metadata, tar::EntryType::Directory)?;
                subdirectories.push(relative);
            } else if kind.is_symlink() {
                let mut header = tar::Header::new_gnu();
                header.set_metadata_in_mode(&metadata, tar::HeaderMode::Complete);
                header.set_entry_type(tar::EntryType::Symlink);
                header.set_size(0);
                builder.append_link(&mut header, &relative, std::fs::read_link(&path)?)?;
            } else if kind.is_file() {
                let identity = (metadata.dev(), metadata.ino());
                if metadata.nlink() > 1 {
                    if let Some(first) = linked.get(&identity) {
                        let mut header = tar::Header::new_gnu();
                        header.set_metadata_in_mode(&metadata, tar::HeaderMode::Complete);
                        header.set_entry_type(tar::EntryType::Link);
                        header.set_size(0);
                        builder.append_link(&mut header, &relative, first)?;
                        stats.entries += 1;
                        stats.hardlinks += 1;
                        continue;
                    }
                    linked.insert(identity, relative.clone());
                }
                // O_NOFOLLOW: the snapshot is read-only, but a name that
                // is a link must never be opened as its target.
                let mut file = std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(&path)?;
                builder.append_file(&relative, &mut file)?;
            } else {
                // Sockets, FIFOs, character and block devices.
                stats.skipped += 1;
                continue;
            }
            stats.entries += 1;
        }
        pending.extend(subdirectories.into_iter().rev());
    }
    Ok(stats)
}

/// An entry with no data: a directory.
fn append_metadata_only<W: Write>(
    builder: &mut tar::Builder<W>,
    name: &Path,
    metadata: &std::fs::Metadata,
    kind: tar::EntryType,
) -> io::Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_metadata_in_mode(metadata, tar::HeaderMode::Complete);
    header.set_entry_type(kind);
    header.set_size(0);
    builder.append_data(&mut header, name, io::empty())
}

/// The root's attributes, applied once everything below it is in place.
struct RootAttributes {
    mode: u32,
    uid: u64,
    gid: u64,
    mtime: u64,
}

/// Unpack a tar stream written by [`append_tree`] into `destination`, an
/// empty directory that exists.
///
/// Ownership is restored only when Bun runs as root (a plain user can't
/// give files away); modes, times, links and holes always are. Entries
/// that would land outside `destination` are refused by the `tar` crate.
/// `entries`, if given, counts each file, directory and link made, for a
/// restore's progress (the root is `destination` itself, not one made).
pub fn unpack_tree<R: Read>(
    reader: R,
    destination: &Path,
    entries: Option<&std::sync::atomic::AtomicU64>,
) -> io::Result<()> {
    let as_root = nix::unistd::geteuid().is_root();
    let mut archive = tar::Archive::new(reader);
    archive.set_preserve_permissions(true);
    archive.set_preserve_ownerships(as_root);
    archive.set_preserve_mtime(true);
    archive.set_unpack_xattrs(false);
    archive.set_overwrite(false);

    let mut root = None;
    let mut directories = Vec::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let is_root = entry
            .path()?
            .components()
            .all(|component| matches!(component, Component::CurDir | Component::RootDir));
        if is_root {
            let header = entry.header();
            root = Some(RootAttributes {
                mode: header.mode()?,
                uid: header.uid()?,
                gid: header.gid()?,
                mtime: header.mtime()?,
            });
            continue;
        }
        // Directories last, deepest first, as the crate's own `unpack`
        // does, so a read-only directory doesn't stop its contents landing.
        let kind = entry.header().entry_type();
        if !matches!(
            kind,
            tar::EntryType::Regular
                | tar::EntryType::Directory
                | tar::EntryType::Symlink
                | tar::EntryType::Link
                | tar::EntryType::GNUSparse
                | tar::EntryType::GNULongName
                | tar::EntryType::GNULongLink
                | tar::EntryType::XHeader
        ) {
            // The writer never makes devices or FIFOs; the crate would
            // write either as an empty regular file.
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{}: an entry kind archives don't hold",
                    String::from_utf8_lossy(&entry.path_bytes())
                ),
            ));
        }
        if kind == tar::EntryType::Directory {
            directories.push(entry);
        } else {
            unpack_one(&mut entry, destination)?;
            count(entries);
        }
    }
    directories.sort_by(|a, b| b.path_bytes().cmp(&a.path_bytes()));
    for mut directory in directories {
        unpack_one(&mut directory, destination)?;
        count(entries);
    }

    if let Some(root) = root {
        apply_root(destination, &root, as_root)?;
    }
    Ok(())
}

fn count(entries: Option<&std::sync::atomic::AtomicU64>) {
    if let Some(entries) = entries {
        entries.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Unpack one entry inside `destination`. The crate answers `Ok(false)` for
/// an entry it skipped (a path with `..` in it, say); an archive we wrote
/// never has one, so that's a damaged or hostile archive, not success.
///
/// The crate checks paths by name: it canonicalises each entry's parent
/// and refuses one outside `destination`. That holds because nothing else
/// writes `destination` while a restore fills it, so no name can change
/// between the check and the write; descriptor-relative opens (`openat`)
/// would hold without that.
fn unpack_one<R: Read>(entry: &mut tar::Entry<'_, R>, destination: &Path) -> io::Result<()> {
    if entry.unpack_in(destination)? {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{}: refused as outside the archive",
                String::from_utf8_lossy(&entry.path_bytes())
            ),
        ))
    }
}

fn apply_root(destination: &Path, root: &RootAttributes, as_root: bool) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if as_root {
        let uid = u32::try_from(root.uid).map_err(io::Error::other)?;
        let gid = u32::try_from(root.gid).map_err(io::Error::other)?;
        std::os::unix::fs::lchown(destination, Some(uid), Some(gid))?;
    }
    std::fs::set_permissions(
        destination,
        std::fs::Permissions::from_mode(root.mode & 0o7777),
    )?;
    let mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(root.mtime);
    std::fs::File::open(destination)?.set_times(std::fs::FileTimes::new().set_modified(mtime))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// Archive `source` and unpack it into a fresh directory.
    fn round_trip(source: &Path) -> (tempfile::TempDir, TreeStats) {
        let mut builder = tar::Builder::new(Vec::new());
        let stats = append_tree(&mut builder, source).unwrap();
        let bytes = builder.into_inner().unwrap();
        let out = tempfile::tempdir().unwrap();
        unpack_tree(bytes.as_slice(), out.path(), None).unwrap();
        (out, stats)
    }

    /// #2115 follow-up: a restore's transfer note counts the entries it
    /// makes, as a cold move's does, so it never reads "0 entries". The
    /// volume's root is the staging itself, not an entry it makes.
    #[test]
    fn unpacking_counts_each_entry_it_makes() {
        let source = tempfile::tempdir().unwrap();
        std::fs::create_dir(source.path().join("dir")).unwrap();
        std::fs::write(source.path().join("dir/file"), b"data").unwrap();
        std::fs::write(source.path().join("top"), b"more").unwrap();
        std::os::unix::fs::symlink("top", source.path().join("link")).unwrap();
        let mut builder = tar::Builder::new(Vec::new());
        append_tree(&mut builder, source.path()).unwrap();
        let bytes = builder.into_inner().unwrap();
        let out = tempfile::tempdir().unwrap();
        let entries = std::sync::atomic::AtomicU64::new(0);
        unpack_tree(bytes.as_slice(), out.path(), Some(&entries)).unwrap();
        assert_eq!(entries.load(std::sync::atomic::Ordering::Relaxed), 4);
    }

    fn mode(path: &Path) -> u32 {
        std::fs::symlink_metadata(path).unwrap().mode() & 0o7777
    }

    #[test]
    fn modes_of_files_directories_and_the_root_come_back() {
        let source = tempfile::tempdir().unwrap();
        let root = source.path();
        std::fs::create_dir(root.join("private")).unwrap();
        std::fs::write(root.join("private/key"), b"k").unwrap();
        std::fs::write(root.join("run.sh"), b"#!/bin/sh").unwrap();
        std::fs::set_permissions(root.join("private/key"), PermissionsExt::from_mode(0o600))
            .unwrap();
        std::fs::set_permissions(root.join("run.sh"), PermissionsExt::from_mode(0o750)).unwrap();
        std::fs::set_permissions(root.join("private"), PermissionsExt::from_mode(0o700)).unwrap();
        std::fs::set_permissions(root, PermissionsExt::from_mode(0o751)).unwrap();

        let (out, _) = round_trip(root);
        assert_eq!(mode(&out.path().join("private/key")), 0o600);
        assert_eq!(mode(&out.path().join("run.sh")), 0o750);
        assert_eq!(mode(&out.path().join("private")), 0o700);
        assert_eq!(mode(out.path()), 0o751);
        assert_eq!(std::fs::read(out.path().join("private/key")).unwrap(), b"k");
    }

    #[test]
    fn modification_times_come_back() {
        let source = tempfile::tempdir().unwrap();
        let file = source.path().join("old");
        std::fs::write(&file, b"x").unwrap();
        let then = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(then))
            .unwrap();
        let (out, _) = round_trip(source.path());
        assert_eq!(
            std::fs::metadata(out.path().join("old"))
                .unwrap()
                .modified()
                .unwrap(),
            then
        );
    }

    #[test]
    fn symlinks_come_back_as_links_with_their_targets() {
        let source = tempfile::tempdir().unwrap();
        let root = source.path();
        std::fs::write(root.join("target"), b"t").unwrap();
        std::os::unix::fs::symlink("target", root.join("relative")).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", root.join("absolute")).unwrap();
        std::os::unix::fs::symlink("nowhere", root.join("dangling")).unwrap();

        let (out, _) = round_trip(root);
        for (name, target) in [
            ("relative", "target"),
            ("absolute", "/etc/passwd"),
            ("dangling", "nowhere"),
        ] {
            let path = out.path().join(name);
            assert!(
                std::fs::symlink_metadata(&path)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "{name}"
            );
            assert_eq!(
                std::fs::read_link(&path).unwrap(),
                Path::new(target),
                "{name}"
            );
        }
    }

    #[test]
    fn hardlinks_come_back_as_one_file_with_several_names() {
        let source = tempfile::tempdir().unwrap();
        let root = source.path();
        std::fs::create_dir(root.join("a")).unwrap();
        std::fs::create_dir(root.join("b")).unwrap();
        std::fs::write(root.join("a/first"), b"shared").unwrap();
        std::fs::hard_link(root.join("a/first"), root.join("b/second")).unwrap();
        std::fs::hard_link(root.join("a/first"), root.join("third")).unwrap();

        let (out, stats) = round_trip(root);
        assert_eq!(stats.hardlinks, 2);
        let inode = |name: &str| std::fs::metadata(out.path().join(name)).unwrap().ino();
        assert_eq!(inode("a/first"), inode("b/second"));
        assert_eq!(inode("a/first"), inode("third"));
        assert_eq!(
            std::fs::metadata(out.path().join("third")).unwrap().nlink(),
            3
        );
        assert_eq!(
            std::fs::read(out.path().join("b/second")).unwrap(),
            b"shared"
        );
    }

    /// Holes are found with `SEEK_HOLE`, which the `tar` crate asks for on
    /// Linux only.
    #[cfg(target_os = "linux")]
    #[test]
    fn sparse_files_come_back_with_their_holes() {
        let source = tempfile::tempdir().unwrap();
        let path = source.path().join("sparse");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(256 * 1024 * 1024).unwrap();
        std::os::unix::fs::FileExt::write_at(&file, b"middle", 128 * 1024 * 1024).unwrap();
        drop(file);
        let on_disk = std::fs::metadata(&path).unwrap().blocks() * 512;
        if on_disk > 1024 * 1024 {
            // This filesystem doesn't make holes (tmpfs does; some don't).
            return;
        }

        let mut builder = tar::Builder::new(Vec::new());
        append_tree(&mut builder, source.path()).unwrap();
        let bytes = builder.into_inner().unwrap();
        assert!(
            bytes.len() < 1024 * 1024,
            "the hole was archived: {} bytes",
            bytes.len()
        );
        let out = tempfile::tempdir().unwrap();
        unpack_tree(bytes.as_slice(), out.path(), None).unwrap();

        let restored = std::fs::metadata(out.path().join("sparse")).unwrap();
        assert_eq!(restored.len(), 256 * 1024 * 1024);
        assert!(
            restored.blocks() * 512 <= 1024 * 1024,
            "the hole was filled"
        );
        let mut middle = [0u8; 6];
        std::os::unix::fs::FileExt::read_exact_at(
            &std::fs::File::open(out.path().join("sparse")).unwrap(),
            &mut middle,
            128 * 1024 * 1024,
        )
        .unwrap();
        assert_eq!(&middle, b"middle");
    }

    #[test]
    fn sockets_and_fifos_are_left_out_and_counted() {
        let source = tempfile::tempdir().unwrap();
        let root = source.path();
        nix::unistd::mkfifo(
            &root.join("pipe"),
            nix::sys::stat::Mode::from_bits_truncate(0o640),
        )
        .unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(root.join("socket")).unwrap();
        std::fs::write(root.join("data"), b"d").unwrap();

        let (out, stats) = round_trip(root);
        assert!(!out.path().join("pipe").exists());
        assert!(!out.path().join("socket").exists());
        assert_eq!(stats.skipped, 2);
        assert_eq!(std::fs::read(out.path().join("data")).unwrap(), b"d");
    }

    #[test]
    fn a_planted_symlink_is_archived_as_a_link_and_never_read() {
        let host = tempfile::tempdir().unwrap();
        std::fs::write(host.path().join("shadow"), b"HOST-SECRET-91b2").unwrap();
        let source = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(host.path().join("shadow"), source.path().join("notes"))
            .unwrap();
        std::os::unix::fs::symlink(host.path(), source.path().join("dir")).unwrap();

        let mut builder = tar::Builder::new(Vec::new());
        append_tree(&mut builder, source.path()).unwrap();
        let bytes = builder.into_inner().unwrap();
        assert!(
            !bytes
                .windows(16)
                .any(|window| window == b"HOST-SECRET-91b2")
        );
    }

    #[test]
    fn the_same_tree_always_gives_the_same_stream() {
        let source = tempfile::tempdir().unwrap();
        for name in ["c", "a", "b"] {
            std::fs::create_dir(source.path().join(name)).unwrap();
            std::fs::write(source.path().join(name).join("f"), name).unwrap();
        }
        let stream = || {
            let mut builder = tar::Builder::new(Vec::new());
            append_tree(&mut builder, source.path()).unwrap();
            builder.into_inner().unwrap()
        };
        assert_eq!(stream(), stream());
    }

    /// A hand-made archive, `entries` as (path, kind, link target, data).
    fn hostile(entries: &[(&str, tar::EntryType, Option<&str>, &[u8])]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for (path, kind, target, data) in entries {
            // Written header by header, so names the builder would refuse
            // (`..`, absolute paths) still get in.
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(*kind);
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            // Owned by whoever runs the test, so a refusal is the entry's
            // own and never a root run failing to read an empty uid.
            header.set_uid(u64::from(nix::unistd::geteuid().as_raw()));
            header.set_gid(u64::from(nix::unistd::getegid().as_raw()));
            header.set_mtime(1_700_000_000);
            let name = &mut header.as_gnu_mut().unwrap().name;
            name[..path.len()].copy_from_slice(path.as_bytes());
            if let Some(target) = target {
                header.set_link_name(target).unwrap();
            }
            header.set_cksum();
            bytes.extend_from_slice(header.as_bytes());
            bytes.extend_from_slice(data);
            bytes.resize(bytes.len().div_ceil(512) * 512, 0);
        }
        bytes.extend_from_slice(&[0; 1024]);
        bytes
    }

    fn refused(entries: &[(&str, tar::EntryType, Option<&str>, &[u8])]) -> tempfile::TempDir {
        let out = tempfile::tempdir().unwrap();
        let bytes = hostile(entries);
        assert!(
            unpack_tree(bytes.as_slice(), out.path(), None).is_err(),
            "{entries:?} was accepted"
        );
        out
    }

    #[test]
    fn a_dot_dot_path_is_an_error_not_a_skip() {
        let parent = tempfile::tempdir().unwrap();
        let destination = parent.path().join("restored");
        std::fs::create_dir(&destination).unwrap();
        let bytes = hostile(&[("../escaped", tar::EntryType::Regular, None, b"x")]);
        assert!(unpack_tree(bytes.as_slice(), &destination, None).is_err());
        assert!(!parent.path().join("escaped").exists());
    }

    #[test]
    fn an_absolute_path_lands_inside_the_destination() {
        let out = tempfile::tempdir().unwrap();
        let bytes = hostile(&[("/etc/planted-by-test", tar::EntryType::Regular, None, b"x")]);
        unpack_tree(bytes.as_slice(), out.path(), None).unwrap();
        assert!(out.path().join("etc/planted-by-test").exists());
        assert!(!Path::new("/etc/planted-by-test").exists());
    }

    #[test]
    fn a_hard_link_to_outside_the_tree_is_refused() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), b"s").unwrap();
        let target = outside.path().join("secret");
        let out = refused(&[(
            "stolen",
            tar::EntryType::Link,
            Some(target.to_str().unwrap()),
            b"",
        )]);
        assert!(!out.path().join("stolen").exists());
        refused(&[("stolen", tar::EntryType::Link, Some("../../secret"), b"")]);
    }

    #[test]
    fn device_and_fifo_entries_are_refused() {
        refused(&[("dev", tar::EntryType::Char, None, b"")]);
        refused(&[("disk", tar::EntryType::Block, None, b"")]);
        let out = refused(&[("pipe", tar::EntryType::Fifo, None, b"")]);
        assert!(!out.path().join("pipe").exists());
    }

    #[test]
    fn a_duplicate_entry_is_refused() {
        refused(&[
            ("twice", tar::EntryType::Regular, None, b"first"),
            ("twice", tar::EntryType::Regular, None, b"second"),
        ]);
    }

    #[test]
    fn a_directory_entry_over_a_symlink_is_refused() {
        let outside = tempfile::tempdir().unwrap();
        let out = refused(&[
            (
                "d",
                tar::EntryType::Symlink,
                Some(outside.path().to_str().unwrap()),
                b"",
            ),
            ("d", tar::EntryType::Directory, None, b""),
        ]);
        assert!(std::fs::read_dir(outside.path()).unwrap().next().is_none());
        drop(out);
    }

    #[test]
    fn an_entry_aimed_outside_the_destination_is_refused() {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        header.set_mode(0o777);
        header.set_uid(u64::from(nix::unistd::geteuid().as_raw()));
        header.set_gid(u64::from(nix::unistd::getegid().as_raw()));
        builder.append_link(&mut header, "escape", "/").unwrap();
        let mut header = tar::Header::new_gnu();
        header.set_size(1);
        header.set_mode(0o644);
        header.set_uid(u64::from(nix::unistd::geteuid().as_raw()));
        header.set_gid(u64::from(nix::unistd::getegid().as_raw()));
        builder
            .append_data(&mut header, "escape/planted", &b"x"[..])
            .unwrap();
        let bytes = builder.into_inner().unwrap();

        let out = tempfile::tempdir().unwrap();
        assert!(unpack_tree(bytes.as_slice(), out.path(), None).is_err());
        assert!(!Path::new("/planted").exists());
    }
}
