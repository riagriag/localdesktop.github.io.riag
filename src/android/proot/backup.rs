//! Full, portable `.tar.gz` backup and restore of the Linux guest filesystem (`files/arch`).

use super::setup::{fake_system_files, mend_package_records, rootfs_archive};
use crate::{
    android::utils::application_context::get_application_context, core::config::arch_fs_root,
};
use flate2::{read::GzDecoder, write::GzEncoder, Compression};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::{self, BufReader, BufWriter, Read, Write},
    os::fd::{FromRawFd, OwnedFd, RawFd},
    os::unix::fs::{symlink, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tar::{Archive, Builder, EntryType, Header};

const META_FILE: &str = ".localdesktop-backup.json";
const REPORT_EVERY: Duration = Duration::from_millis(250);

#[derive(Serialize, Deserialize)]
struct BackupMeta {
    version: u32,
    arch_roots: Vec<String>,
}

struct Progress<'a> {
    files: Arc<AtomicU64>,
    bytes: u64,
    last: Instant,
    label: &'static str,
    cb: &'a mut dyn FnMut(&str),
}

impl<'a> Progress<'a> {
    fn new(label: &'static str, files: Arc<AtomicU64>, cb: &'a mut dyn FnMut(&str)) -> Self {
        Self {
            files,
            bytes: 0,
            last: Instant::now() - REPORT_EVERY,
            label,
            cb,
        }
    }

    fn tick(&mut self, files: u64, bytes: u64, force: bool) {
        if files > 0 {
            self.files.fetch_add(files, Ordering::Relaxed);
        }
        self.bytes += bytes;
        if force || self.last.elapsed() >= REPORT_EVERY {
            self.last = Instant::now();
            let mb = self.bytes as f64 / (1024.0 * 1024.0);
            let count = self.files.load(Ordering::Relaxed);
            (self.cb)(&format!("{}: {mb:.1} MB ({count} files)", self.label));
        }
    }
}

struct CountedWriter<W> {
    inner: W,
    written: u64,
}

impl<W: Write> Write for CountedWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

struct CountedReader<'a, R> {
    inner: R,
    progress: Progress<'a>,
}

impl<R: Read> Read for CountedReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.progress.tick(0, n as u64, false);
        Ok(n)
    }
}

fn known_roots(fs_root: &Path) -> Vec<String> {
    let mut roots = vec![fs_root.to_string_lossy().into_owned()];
    if let Ok(canon) = fs::canonicalize(fs_root) {
        let s = canon.to_string_lossy().into_owned();
        if !roots.contains(&s) {
            roots.push(s);
        }
    }
    roots.sort_by_key(|it| std::cmp::Reverse(it.len()));
    roots
}

fn should_skip_children(rel: &Path, include_tmp: bool, include_cache: bool) -> bool {
    let mut parts = rel.components().filter_map(|c| match c {
        Component::Normal(s) => Some(s.to_string_lossy()),
        _ => None,
    });
    let Some(first) = parts.next() else {
        return false;
    };
    let second = parts.next();
    let third = parts.next();
    match (first.as_ref(), second.as_deref(), third.as_deref()) {
        ("proc" | "sys" | "run" | "dev", _, _) => true,
        ("opt", Some("localdesktop-pacman"), _) => true,
        ("tmp", _, _) if !include_tmp => true,
        ("var", Some("cache"), Some("pacman")) if !include_cache => {
            parts.next().as_deref() == Some("pkg")
        }
        ("root", Some(".cache"), _) if !include_cache => true,
        ("home", Some(_), Some(".cache")) if !include_cache => true,
        _ => false,
    }
}

fn should_skip_entry(rel: &Path) -> bool {
    let s = rel.to_string_lossy();
    s == "var/lib/pacman/db.lck"
        || s == "opt/localdesktop-pacman"
        || s.starts_with("opt/localdesktop-pacman/")
}

fn fill_header(header: &mut Header, meta: &Metadata, size: u64, kind: EntryType) {
    header.set_entry_type(kind);
    header.set_size(size);
    header.set_mode(meta.mode());
    header.set_uid(meta.uid() as u64);
    header.set_gid(meta.gid() as u64);
    if let Ok(mtime) = meta.modified() {
        if let Ok(dur) = mtime.duration_since(std::time::UNIX_EPOCH) {
            header.set_mtime(dur.as_secs());
        }
    }
}

fn append_dir_entry<W: Write>(
    builder: &mut Builder<W>,
    rel: &Path,
    meta: &Metadata,
) -> io::Result<()> {
    let mut header = Header::new_gnu();
    fill_header(&mut header, meta, 0, EntryType::Directory);
    builder.append_data(&mut header, rel, io::empty())
}

fn append_file_entry<W: Write>(
    builder: &mut Builder<W>,
    path: &Path,
    rel: &Path,
    meta: &Metadata,
) -> io::Result<u64> {
    let mut restored_mode = None;
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            let orig = meta.mode();
            fs::set_permissions(path, fs::Permissions::from_mode(orig | 0o400))?;
            restored_mode = Some(orig);
            File::open(path)?
        }
        Err(e) => return Err(e),
    };
    let len = meta.len();
    let mut header = Header::new_gnu();
    fill_header(&mut header, meta, len, EntryType::Regular);
    let res = builder.append_data(&mut header, rel, file);
    if let Some(orig) = restored_mode {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(orig));
    }
    res?;
    Ok(len)
}

fn walk_backup<W: Write>(
    builder: &mut Builder<W>,
    fs_root: &Path,
    dir: &Path,
    include_tmp: bool,
    include_cache: bool,
    progress: &mut Progress<'_>,
) -> io::Result<()> {
    let mut entries: Vec<_> = fs::read_dir(dir)?.collect::<io::Result<_>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let rel = path
            .strip_prefix(fs_root)
            .map_err(|e| io::Error::other(e.to_string()))?;
        if should_skip_entry(rel) {
            continue;
        }
        let meta = fs::symlink_metadata(&path)?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            let target = fs::read_link(&path)?;
            let mut header = Header::new_gnu();
            fill_header(&mut header, &meta, 0, EntryType::Symlink);
            builder.append_link(&mut header, rel, &target)?;
            progress.tick(1, 0, false);
        } else if ft.is_dir() {
            append_dir_entry(builder, rel, &meta)?;
            progress.tick(1, 0, false);
            if !should_skip_children(rel, include_tmp, include_cache) {
                walk_backup(
                    builder,
                    fs_root,
                    &path,
                    include_tmp,
                    include_cache,
                    progress,
                )?;
            }
        } else if ft.is_file() {
            let len = append_file_entry(builder, &path, rel, &meta)?;
            progress.tick(1, len, false);
        } else if ft.is_socket() || ft.is_fifo() || ft.is_char_device() || ft.is_block_device() {
            continue;
        }
    }
    Ok(())
}

/// Stream a portable `.tar.gz` backup of `arch_fs_root()` to `fd` (takes ownership of `fd`).
pub fn backup(
    fd: RawFd,
    include_tmp: bool,
    include_cache: bool,
    mut on_progress: impl FnMut(&str),
) -> Result<String, String> {
    let file = unsafe { File::from(OwnedFd::from_raw_fd(fd)) };
    let fs_root = Path::new(arch_fs_root());
    if !fs_root.exists() {
        return Err("No Linux system is installed to back up.".into());
    }

    let meta = BackupMeta {
        version: 1,
        arch_roots: known_roots(fs_root),
    };
    let meta_bytes = serde_json::to_vec_pretty(&meta).map_err(|e| e.to_string())?;

    let counted = CountedWriter {
        inner: BufWriter::with_capacity(256 * 1024, file),
        written: 0,
    };
    let gz = GzEncoder::new(counted, Compression::new(2));
    let mut builder = Builder::new(gz);
    builder.follow_symlinks(false);

    let mut header = Header::new_gnu();
    header.set_entry_type(EntryType::Regular);
    header.set_size(meta_bytes.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    builder
        .append_data(&mut header, META_FILE, meta_bytes.as_slice())
        .map_err(|e| format!("Failed to write backup metadata: {e}"))?;

    let total_files = Arc::new(AtomicU64::new(0));
    let mut progress = Progress::new("Backing up", total_files.clone(), &mut on_progress);
    walk_backup(
        &mut builder,
        fs_root,
        fs_root,
        include_tmp,
        include_cache,
        &mut progress,
    )
    .map_err(|e| format!("Backup failed: {e}"))?;
    progress.tick(0, 0, true);
    let total_files = total_files.load(Ordering::Relaxed);

    let gz = builder
        .into_inner()
        .map_err(|e| format!("Failed to finish archive: {e}"))?;
    let mut counted = gz
        .finish()
        .map_err(|e| format!("Failed to finish compression: {e}"))?;
    counted
        .flush()
        .map_err(|e| format!("Failed to flush backup: {e}"))?;
    let compressed_mb = counted.written as f64 / (1024.0 * 1024.0);
    let _ = counted.inner.into_inner().map(|f| f.sync_all());

    Ok(format!(
        "Backup complete: {compressed_mb:.1} MB compressed ({total_files} files)"
    ))
}

fn sanitize_rel(path: &Path) -> Result<PathBuf, String> {
    let mut clean = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(part) => clean.push(part),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("Unsafe path in archive: {}", path.display()));
            }
        }
    }
    Ok(clean)
}

fn rewrite_symlink(target: &Path, old_roots: &[String], new_root: &str) -> PathBuf {
    let Some(raw) = target.to_str() else {
        return target.to_path_buf();
    };
    for old in old_roots {
        let old = old.trim_end_matches('/');
        if raw == old {
            return PathBuf::from(new_root);
        }
        if let Some(rest) = raw.strip_prefix(old).filter(|r| r.starts_with('/')) {
            return PathBuf::from(format!("{new_root}{rest}"));
        }
    }
    // Fallback for cross-package / multi-user backups even without matching metadata:
    // PRoot's `link2symlink` stores `/data/.../files/arch/.proot.l2s/...`.
    if raw.starts_with("/data/") {
        if let Some(pos) = raw.find("/files/arch/") {
            let rest = &raw[pos + "/files/arch".len()..];
            return PathBuf::from(format!("{new_root}{rest}"));
        }
        if raw.ends_with("/files/arch") {
            return PathBuf::from(new_root);
        }
    }
    target.to_path_buf()
}

fn make_writable_tree(path: &Path) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_symlink() {
        return;
    }
    if meta.is_dir() {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(meta.mode() | 0o700));
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                make_writable_tree(&entry.path());
            }
        }
    } else {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(meta.mode() | 0o200));
    }
}

fn remove_tree(path: &Path) -> io::Result<()> {
    if !path.exists() && fs::symlink_metadata(path).is_err() {
        return Ok(());
    }
    make_writable_tree(path);
    fs::remove_dir_all(path)
}

fn extract_to_staging(
    file: File,
    staging: &Path,
    new_root: &str,
    on_progress: &mut dyn FnMut(&str),
) -> Result<u64, String> {
    let files_done = Arc::new(AtomicU64::new(0));
    let reader = CountedReader {
        inner: BufReader::with_capacity(256 * 1024, file),
        progress: Progress::new("Restoring", files_done.clone(), on_progress),
    };
    let mut archive = Archive::new(GzDecoder::new(reader));
    let mut old_roots: Vec<String> = Vec::new();
    let mut dir_modes: Vec<(PathBuf, u32)> = Vec::new();

    let mut entries = archive
        .entries()
        .map_err(|e| format!("Invalid backup archive: {e}"))?;

    while let Some(next) = entries.next() {
        let mut entry = next.map_err(|e| format!("Corrupt backup entry: {e}"))?;
        let path = entry
            .path()
            .map_err(|e| format!("Invalid path in backup: {e}"))?
            .into_owned();
        let rel = sanitize_rel(&path)?;
        if rel.as_os_str().is_empty() {
            continue;
        }
        if rel == Path::new(META_FILE) {
            let mut buf = Vec::new();
            entry
                .read_to_end(&mut buf)
                .map_err(|e| format!("Failed reading backup metadata: {e}"))?;
            if let Ok(meta) = serde_json::from_slice::<BackupMeta>(&buf) {
                old_roots = meta.arch_roots;
                old_roots.sort_by_key(|it| std::cmp::Reverse(it.len()));
            }
            continue;
        }

        let kind = entry.header().entry_type();
        let mode = entry.header().mode().unwrap_or(0o755);
        let dest = staging.join(&rel);
        files_done.fetch_add(1, Ordering::Relaxed);

        if kind.is_dir() {
            fs::create_dir_all(&dest)
                .map_err(|e| format!("Failed creating {}: {e}", rel.display()))?;
            let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(mode | 0o700));
            dir_modes.push((dest, mode));
        } else if kind.is_symlink() {
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("Failed creating parent for {}: {e}", rel.display()))?;
            }
            let _ = fs::remove_file(&dest);
            let target = entry
                .link_name()
                .map_err(|e| format!("Invalid symlink target: {e}"))?
                .ok_or_else(|| format!("Missing symlink target for {}", rel.display()))?;
            let target = rewrite_symlink(&target, &old_roots, new_root);
            symlink(&target, &dest)
                .map_err(|e| format!("Failed creating symlink {}: {e}", rel.display()))?;
        } else if kind.is_hard_link() {
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("Failed creating parent for {}: {e}", rel.display()))?;
            }
            let _ = fs::remove_file(&dest);
            let target = entry
                .link_name()
                .map_err(|e| format!("Invalid hardlink target: {e}"))?
                .ok_or_else(|| format!("Missing hardlink target for {}", rel.display()))?;
            let target = staging.join(sanitize_rel(&target)?);
            if fs::hard_link(&target, &dest).is_err() {
                fs::copy(&target, &dest)
                    .map_err(|e| format!("Failed copying hardlink {}: {e}", rel.display()))?;
            }
            let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(mode));
        } else if kind.is_file() {
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("Failed creating parent for {}: {e}", rel.display()))?;
            }
            let _ = fs::remove_file(&dest);
            let mut out = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(mode | 0o200)
                .open(&dest)
                .map_err(|e| format!("Failed writing {}: {e}", rel.display()))?;
            io::copy(&mut entry, &mut out)
                .map_err(|e| format!("Failed extracting {}: {e}", rel.display()))?;
            drop(out);
            let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(mode));
        }
    }

    if !staging.join("etc/passwd").exists() || !staging.join("usr").exists() {
        return Err("Archive does not look like a Local Desktop Linux backup.".into());
    }

    dir_modes.sort_by_key(|(p, _)| std::cmp::Reverse(p.as_os_str().len()));
    for (dir, mode) in dir_modes {
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(mode));
    }

    for (dir, mode) in [
        ("proc", 0o700),
        ("sys", 0o700),
        ("sys/.empty", 0o700),
        ("run", 0o755),
        ("dev", 0o755),
        ("tmp", 0o1777),
    ] {
        let p = staging.join(dir);
        let _ = fs::create_dir_all(&p);
        let _ = fs::set_permissions(&p, fs::Permissions::from_mode(mode));
    }

    Ok(files_done.load(Ordering::Relaxed))
}

/// Restore a `.tar.gz` backup from `fd` into `arch_fs_root()` atomically via `arch.restoring`.
pub fn restore(fd: RawFd, mut on_progress: impl FnMut(&str)) -> Result<String, String> {
    let file = unsafe { File::from(OwnedFd::from_raw_fd(fd)) };
    let data_dir = &get_application_context().data_dir;
    let fs_root = Path::new(arch_fs_root());
    let new_root = fs_root.to_string_lossy().into_owned();
    let staging = data_dir.join("arch.restoring");
    let old = data_dir.join("arch.old");

    let _ = remove_tree(&staging);
    fs::create_dir_all(&staging).map_err(|e| format!("Couldn't prepare staging folder: {e}"))?;

    let files_count = match extract_to_staging(file, &staging, &new_root, &mut on_progress) {
        Ok(n) => n,
        Err(e) => {
            let _ = remove_tree(&staging);
            return Err(e);
        }
    };

    on_progress("Replacing Linux system...");
    let _ = remove_tree(&old);
    let had_old = fs_root.exists() || fs::symlink_metadata(fs_root).is_ok();
    if had_old {
        if let Err(e) = fs::rename(fs_root, &old) {
            let _ = remove_tree(&staging);
            return Err(format!("Failed moving old Linux folder aside: {e}"));
        }
    }
    if let Err(e) = fs::rename(&staging, fs_root) {
        if had_old {
            let _ = fs::rename(&old, fs_root);
        }
        let _ = remove_tree(&staging);
        return Err(format!(
            "Failed putting restored Linux folder in place: {e}"
        ));
    }

    rustix::fs::sync();
    if had_old {
        let _ = remove_tree(&old);
    }
    let _ = fs::remove_file(rootfs_archive());
    let _ = fs::remove_file(rootfs_archive().with_extension("xz.part"));
    let _ = remove_tree(&data_dir.join("archlinux-aarch64"));

    fake_system_files();
    mend_package_records();

    Ok(format!("Restore complete ({files_count} entries)"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skip_rules() {
        assert!(should_skip_children(Path::new("proc"), true, true));
        assert!(should_skip_children(Path::new("sys"), true, true));
        assert!(should_skip_children(Path::new("tmp"), false, true));
        assert!(!should_skip_children(Path::new("tmp"), true, true));
        assert!(should_skip_children(
            Path::new("var/cache/pacman/pkg"),
            true,
            false
        ));
        assert!(!should_skip_children(
            Path::new("var/cache/pacman/pkg"),
            true,
            true
        ));
        assert!(should_skip_children(
            Path::new("home/alice/.cache"),
            true,
            false
        ));
        assert!(!should_skip_children(
            Path::new("home/alice/.config"),
            true,
            false
        ));
    }

    #[test]
    fn symlink_rewriting() {
        let old_roots = vec!["/data/user/0/io.github.localdesktop/files/arch".to_string()];
        let new_root = "/data/user/10/io.github.localdesktop.riag/files/arch";
        assert_eq!(
            rewrite_symlink(
                Path::new("/data/user/0/io.github.localdesktop/files/arch/.proot.l2s/00001"),
                &old_roots,
                new_root
            ),
            PathBuf::from("/data/user/10/io.github.localdesktop.riag/files/arch/.proot.l2s/00001")
        );
        assert_eq!(
            rewrite_symlink(Path::new("../lib/libfoo.so"), &old_roots, new_root),
            PathBuf::from("../lib/libfoo.so")
        );
        assert_eq!(
            rewrite_symlink(
                Path::new("/data/data/io.github.other/files/arch/.proot.l2s/abc"),
                &[],
                new_root
            ),
            PathBuf::from("/data/user/10/io.github.localdesktop.riag/files/arch/.proot.l2s/abc")
        );
    }

    #[test]
    fn sanitize_rejects_traversal() {
        assert!(sanitize_rel(Path::new("../etc/passwd")).is_err());
        assert!(sanitize_rel(Path::new("/etc/passwd")).is_err());
        assert_eq!(
            sanitize_rel(Path::new("./usr/bin/bash")).unwrap(),
            PathBuf::from("usr/bin/bash")
        );
    }
}
