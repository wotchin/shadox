#![cfg(all(target_os = "linux", feature = "fuse"))]

use crate::versioned_fs::WorkspaceOperationRecorder;
use fuser::{
    Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo,
    LockOwner, MountOption, OpenFlags, RenameFlags, ReplyAttr, ReplyCreate, ReplyData,
    ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyLock, ReplyOpen, ReplyWrite, ReplyXattr, Request,
    TimeOrNow, WriteFlags,
};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use uuid::Uuid;

const ROOT_INO: INodeNo = INodeNo(1);
const TTL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone)]
pub struct FuseMountSpec {
    pub backing: PathBuf,
    pub mountpoint: PathBuf,
    pub workspace: PathBuf,
    pub run_id: Uuid,
    pub commit_on_unmount: bool,
}

pub fn mount_recording_fuse(spec: FuseMountSpec) -> anyhow::Result<()> {
    let fs = RecordingFuse::new(&spec)?;
    let mut options = Config::default();
    options.mount_options = vec![
        MountOption::FSName("shadox".to_string()),
        MountOption::Subtype("shadox".to_string()),
        MountOption::RW,
        MountOption::DefaultPermissions,
    ];
    fuser::mount2(fs, &spec.mountpoint, &options)?;
    Ok(())
}

struct RecordingFuse {
    backing: PathBuf,
    recorder: Arc<Mutex<Option<WorkspaceOperationRecorder>>>,
    commit_on_unmount: bool,
    inodes: Mutex<InodeTable>,
    next_ino: AtomicU64,
}

impl RecordingFuse {
    fn new(spec: &FuseMountSpec) -> anyhow::Result<Self> {
        let backing = fs::canonicalize(&spec.backing)?;
        fs::create_dir_all(&spec.mountpoint)?;
        let (recorder, _) = WorkspaceOperationRecorder::begin(&spec.workspace, spec.run_id)?;
        let mut inodes = InodeTable::default();
        inodes.by_ino.insert(ROOT_INO, PathBuf::new());
        inodes.by_path.insert(PathBuf::new(), ROOT_INO);
        Ok(Self {
            backing,
            recorder: Arc::new(Mutex::new(Some(recorder))),
            commit_on_unmount: spec.commit_on_unmount,
            inodes: Mutex::new(inodes),
            next_ino: AtomicU64::new(2),
        })
    }

    fn path_for_ino(&self, ino: INodeNo) -> anyhow::Result<PathBuf> {
        let inodes = self.inodes.lock().expect("inode table poisoned");
        let relative = inodes
            .by_ino
            .get(&ino)
            .ok_or_else(|| anyhow::anyhow!("unknown inode {ino:?}"))?;
        Ok(self.backing.join(relative))
    }

    fn relative_for_ino(&self, ino: INodeNo) -> anyhow::Result<PathBuf> {
        let inodes = self.inodes.lock().expect("inode table poisoned");
        inodes
            .by_ino
            .get(&ino)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("unknown inode {ino:?}"))
    }

    fn child_relative(&self, parent: INodeNo, name: &OsStr) -> anyhow::Result<PathBuf> {
        ensure_safe_child_name(name)?;
        let mut relative = self.relative_for_ino(parent)?;
        relative.push(name);
        Ok(relative)
    }

    fn child_path(&self, parent: INodeNo, name: &OsStr) -> anyhow::Result<(PathBuf, PathBuf)> {
        let relative = self.child_relative(parent, name)?;
        Ok((self.backing.join(&relative), relative))
    }

    fn remember_path(&self, relative: PathBuf) -> INodeNo {
        let mut inodes = self.inodes.lock().expect("inode table poisoned");
        inodes.remember_path(relative, &self.next_ino)
    }

    fn forget_path(&self, relative: &Path) {
        let mut inodes = self.inodes.lock().expect("inode table poisoned");
        inodes.forget_subtree(relative);
    }

    fn move_path(&self, source: &Path, target: PathBuf) {
        let mut inodes = self.inodes.lock().expect("inode table poisoned");
        inodes.move_subtree(source, &target);
    }

    fn parent_ino_for(&self, relative: &Path) -> INodeNo {
        let mut inodes = self.inodes.lock().expect("inode table poisoned");
        inodes.parent_ino_for(relative, &self.next_ino)
    }

    fn record<F>(&self, op: F) -> anyhow::Result<()>
    where
        F: FnOnce(&WorkspaceOperationRecorder) -> anyhow::Result<()>,
    {
        let recorder = self.recorder.lock().expect("recorder poisoned");
        let Some(recorder) = recorder.as_ref() else {
            return Ok(());
        };
        op(recorder)
    }
}

impl Filesystem for RecordingFuse {
    fn destroy(&mut self) {
        if let Some(recorder) = self.recorder.lock().expect("recorder poisoned").take() {
            let _ = recorder.finish(self.commit_on_unmount);
        }
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        match self.child_path(parent, name).and_then(|(path, relative)| {
            let attr = file_attr(self.remember_path(relative), &path)?;
            Ok(attr)
        }) {
            Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
            Err(error) => reply.error(errno_for_error(&error)),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        match self
            .path_for_ino(ino)
            .and_then(|path| file_attr(ino, &path))
        {
            Ok(attr) => reply.attr(&TTL, &attr),
            Err(error) => reply.error(errno_for_error(&error)),
        }
    }

    fn open(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        match self
            .path_for_ino(ino)
            .and_then(|path| metadata_without_symlink(&path))
        {
            Ok(metadata) if metadata.is_file() => {
                reply.opened(FileHandle(ino.0), FopenFlags::empty())
            }
            Ok(_) => reply.error(Errno::EISDIR),
            Err(error) => reply.error(errno_for_error(&error)),
        }
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<fuser::LockOwner>,
        reply: ReplyData,
    ) {
        let result = self.path_for_ino(ino).and_then(|path| {
            let mut file = open_regular_file_for_read(&path)?;
            file.seek(SeekFrom::Start(offset))?;
            let mut buf = vec![0; size as usize];
            let read = file.read(&mut buf)?;
            buf.truncate(read);
            Ok(buf)
        });
        match result {
            Ok(data) => reply.data(&data),
            Err(error) => reply.error(errno_for_error(&error)),
        }
    }

    fn write(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<fuser::LockOwner>,
        reply: ReplyWrite,
    ) {
        let result = self.path_for_ino(ino).and_then(|path| {
            let relative = self.relative_for_ino(ino)?;
            let mut file = open_regular_file_for_write(&path)?;
            file.seek(SeekFrom::Start(offset))?;
            file.write_all(data)?;
            self.record(|recorder| {
                recorder.record_write(relative_to_string(&relative), offset, data)?;
                Ok(())
            })?;
            Ok(data.len() as u32)
        });
        match result {
            Ok(written) => reply.written(written),
            Err(error) => reply.error(errno_for_error(&error)),
        }
    }

    fn create(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        _flags: i32,
        reply: ReplyCreate,
    ) {
        let result = self.child_path(parent, name).and_then(|(path, relative)| {
            create_new_regular_file_no_follow(&path, mode, umask)?;
            let mode = creation_mode(mode, umask);
            self.record(|recorder| {
                recorder.record_create_file_with_mode(relative_to_string(&relative), mode)?;
                Ok(())
            })?;
            let ino = self.remember_path(relative);
            let attr = file_attr(ino, &path)?;
            Ok((ino, attr))
        });
        match result {
            Ok((ino, attr)) => reply.created(
                &TTL,
                &attr,
                Generation(0),
                FileHandle(ino.0),
                FopenFlags::empty(),
            ),
            Err(error) => reply.error(errno_for_error(&error)),
        }
    }

    fn mkdir(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        reply: ReplyEntry,
    ) {
        let result = self.child_path(parent, name).and_then(|(path, relative)| {
            create_directory_no_follow(&path, mode, umask)?;
            let mode = creation_mode(mode, umask);
            self.record(|recorder| {
                recorder.record_create_dir_with_mode(relative_to_string(&relative), mode)?;
                Ok(())
            })?;
            let attr = file_attr(self.remember_path(relative), &path)?;
            Ok(attr)
        });
        match result {
            Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
            Err(error) => reply.error(errno_for_error(&error)),
        }
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let result = self.child_path(parent, name).and_then(|(path, relative)| {
            remove_regular_file_no_follow(&path)?;
            self.forget_path(&relative);
            self.record(|recorder| {
                recorder.record_delete_path(relative_to_string(&relative))?;
                Ok(())
            })
        });
        reply_from_unit(result, reply);
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let result = self.child_path(parent, name).and_then(|(path, relative)| {
            remove_empty_directory_no_follow(&path)?;
            self.forget_path(&relative);
            self.record(|recorder| {
                recorder.record_delete_path(relative_to_string(&relative))?;
                Ok(())
            })
        });
        reply_from_unit(result, reply);
    }

    fn rename(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        reply: ReplyEmpty,
    ) {
        let result = self
            .child_path(parent, name)
            .and_then(|(source, source_relative)| {
                let (target, target_relative) = self.child_path(newparent, newname)?;
                rename_path_no_follow(&source, &target, flags)?;
                self.move_path(&source_relative, target_relative.clone());
                self.record(|recorder| {
                    recorder.record_rename_path(
                        relative_to_string(&source_relative),
                        relative_to_string(&target_relative),
                    )?;
                    Ok(())
                })
            });
        reply_from_unit(result, reply);
    }

    fn symlink(
        &self,
        _req: &Request,
        _parent: INodeNo,
        _link_name: &OsStr,
        _target: &Path,
        reply: ReplyEntry,
    ) {
        reply.error(unsupported_posix_errno());
    }

    fn link(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _newparent: INodeNo,
        _newname: &OsStr,
        reply: ReplyEntry,
    ) {
        reply.error(unsupported_posix_errno());
    }

    fn setxattr(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _name: &OsStr,
        _value: &[u8],
        _flags: i32,
        _position: u32,
        reply: ReplyEmpty,
    ) {
        reply.error(unsupported_posix_errno());
    }

    fn getxattr(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _name: &OsStr,
        _size: u32,
        reply: ReplyXattr,
    ) {
        reply.error(unsupported_posix_errno());
    }

    fn listxattr(&self, _req: &Request, _ino: INodeNo, _size: u32, reply: ReplyXattr) {
        reply.error(unsupported_posix_errno());
    }

    fn removexattr(&self, _req: &Request, _ino: INodeNo, _name: &OsStr, reply: ReplyEmpty) {
        reply.error(unsupported_posix_errno());
    }

    fn getlk(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _lock_owner: LockOwner,
        _start: u64,
        _end: u64,
        _typ: i32,
        _pid: u32,
        reply: ReplyLock,
    ) {
        reply.error(unsupported_posix_errno());
    }

    fn setlk(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _lock_owner: LockOwner,
        _start: u64,
        _end: u64,
        _typ: i32,
        _pid: u32,
        _sleep: bool,
        reply: ReplyEmpty,
    ) {
        reply.error(unsupported_posix_errno());
    }

    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        _mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<fuser::BsdFileFlags>,
        reply: ReplyAttr,
    ) {
        let result = self.path_for_ino(ino).and_then(|path| {
            let relative = self.relative_for_ino(ino)?;
            if let Some(size) = size {
                open_regular_file_for_write(&path)?.set_len(size)?;
                self.record(|recorder| {
                    recorder.record_truncate(relative_to_string(&relative), size)?;
                    Ok(())
                })?;
            }
            if let Some(mode) = mode {
                let mode = chmod_mode(mode);
                let metadata = metadata_without_symlink(&path)?;
                let mut permissions = metadata.permissions();
                permissions.set_mode(mode);
                fs::set_permissions(&path, permissions)?;
                self.record(|recorder| {
                    recorder.record_chmod(relative_to_string(&relative), mode)?;
                    Ok(())
                })?;
            }
            file_attr(ino, &path)
        });
        match result {
            Ok(attr) => reply.attr(&TTL, &attr),
            Err(error) => reply.error(errno_for_error(&error)),
        }
    }

    fn fsync(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        let result = self.path_for_ino(ino).and_then(|path| {
            sync_regular_file_no_follow(&path)?;
            let relative = self.relative_for_ino(ino)?;
            self.record(|recorder| {
                recorder.record_fsync(relative_to_string(&relative))?;
                Ok(())
            })
        });
        reply_from_unit(result, reply);
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let result = self.path_for_ino(ino).and_then(|path| {
            ensure_directory_without_symlink(&path)?;
            let relative = self.relative_for_ino(ino)?;
            let mut entries = Vec::new();
            entries.push((ino, FileType::Directory, ".".into()));
            if ino != ROOT_INO {
                let parent_ino = self.parent_ino_for(&relative);
                entries.push((parent_ino, FileType::Directory, "..".into()));
            }
            for entry in fs::read_dir(path)? {
                let entry = entry?;
                let metadata = fs::symlink_metadata(entry.path())?;
                if metadata.file_type().is_symlink() {
                    continue;
                }
                let mut child = relative.clone();
                child.push(entry.file_name());
                let child_ino = self.remember_path(child);
                let kind = file_kind(&metadata)?;
                entries.push((child_ino, kind, entry.file_name()));
            }
            Ok(entries)
        });
        match result {
            Ok(entries) => {
                for (index, (ino, kind, name)) in
                    entries.into_iter().enumerate().skip(offset as usize)
                {
                    if reply.add(ino, (index + 1) as u64, kind, name) {
                        break;
                    }
                }
                reply.ok();
            }
            Err(error) => reply.error(errno_for_error(&error)),
        }
    }
}

#[derive(Default)]
struct InodeTable {
    by_ino: BTreeMap<INodeNo, PathBuf>,
    by_path: BTreeMap<PathBuf, INodeNo>,
}

impl InodeTable {
    fn remember_path(&mut self, relative: PathBuf, next_ino: &AtomicU64) -> INodeNo {
        if let Some(ino) = self.by_path.get(&relative) {
            return *ino;
        }
        let ino = INodeNo(next_ino.fetch_add(1, Ordering::Relaxed));
        self.by_path.insert(relative.clone(), ino);
        self.by_ino.insert(ino, relative);
        ino
    }

    fn parent_ino_for(&mut self, relative: &Path, next_ino: &AtomicU64) -> INodeNo {
        let parent = relative
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_default();
        self.remember_path(parent, next_ino)
    }

    fn forget_subtree(&mut self, relative: &Path) {
        let paths = self
            .by_path
            .keys()
            .filter(|path| path.as_path() == relative || path.starts_with(relative))
            .cloned()
            .collect::<Vec<_>>();
        for path in paths {
            if let Some(ino) = self.by_path.remove(&path) {
                self.by_ino.remove(&ino);
            }
        }
    }

    fn move_subtree(&mut self, source: &Path, target: &Path) {
        if source == target {
            return;
        }
        self.forget_subtree(target);
        let paths = self
            .by_path
            .iter()
            .filter(|(path, _)| path.as_path() == source || path.starts_with(source))
            .map(|(path, ino)| (path.clone(), *ino))
            .collect::<Vec<_>>();
        for (path, ino) in paths {
            self.by_path.remove(&path);
            let suffix = path.strip_prefix(source).unwrap_or_else(|_| Path::new(""));
            let moved = target.join(suffix);
            self.by_path.insert(moved.clone(), ino);
            self.by_ino.insert(ino, moved);
        }
    }
}

fn file_attr(ino: INodeNo, path: &Path) -> anyhow::Result<FileAttr> {
    let metadata = metadata_without_symlink(path)?;
    let kind = file_kind(&metadata)?;
    let perm = (metadata.mode() & 0o7777) as u16;
    Ok(FileAttr {
        ino,
        size: metadata.len(),
        blocks: metadata.blocks(),
        atime: metadata.accessed().unwrap_or(SystemTime::UNIX_EPOCH),
        mtime: metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
        ctime: metadata_change_time(&metadata),
        crtime: metadata.created().unwrap_or(SystemTime::UNIX_EPOCH),
        kind,
        perm,
        nlink: metadata.nlink() as u32,
        uid: metadata.uid(),
        gid: metadata.gid(),
        rdev: metadata.rdev() as u32,
        blksize: metadata.blksize() as u32,
        flags: 0,
    })
}

fn metadata_change_time(metadata: &fs::Metadata) -> SystemTime {
    system_time_from_unix_parts(metadata.ctime(), metadata.ctime_nsec())
}

fn system_time_from_unix_parts(seconds: i64, nanos: i64) -> SystemTime {
    let nanos = nanos.clamp(0, 999_999_999) as u32;
    if seconds >= 0 {
        SystemTime::UNIX_EPOCH + Duration::new(seconds as u64, nanos)
    } else if nanos == 0 {
        SystemTime::UNIX_EPOCH - Duration::new(seconds.unsigned_abs(), 0)
    } else {
        SystemTime::UNIX_EPOCH
            - Duration::new(
                seconds.unsigned_abs().saturating_sub(1),
                1_000_000_000 - nanos,
            )
    }
}

fn metadata_without_symlink(path: &Path) -> anyhow::Result<fs::Metadata> {
    ensure_no_symlink_components(path)?;
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        return Err(anyhow::anyhow!(
            "symlinks are not exposed through shadox FUSE"
        ));
    }
    Ok(metadata)
}

fn ensure_safe_child_name(name: &OsStr) -> anyhow::Result<()> {
    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(std::path::Component::Normal(_)), None) => Ok(()),
        _ => Err(anyhow::anyhow!(
            "FUSE child name must be a single path component"
        )),
    }
}

fn ensure_no_symlink_components(path: &Path) -> anyhow::Result<()> {
    let mut checked = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::Prefix(_) | std::path::Component::RootDir => {
                checked.push(component.as_os_str());
            }
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                return Err(anyhow::anyhow!(
                    "paths exposed through shadox FUSE must not contain parent components"
                ));
            }
            std::path::Component::Normal(value) => {
                checked.push(value);
                let metadata = fs::symlink_metadata(&checked)?;
                if metadata.file_type().is_symlink() {
                    return Err(anyhow::anyhow!(
                        "symlinks are not exposed through shadox FUSE"
                    ));
                }
            }
        }
    }
    Ok(())
}

fn ensure_regular_file(path: &Path) -> anyhow::Result<()> {
    let metadata = metadata_without_symlink(path)?;
    if !metadata.is_file() {
        return Err(anyhow::anyhow!(
            "path is not a regular file: {}",
            path.display()
        ));
    }
    Ok(())
}

fn ensure_directory_without_symlink(path: &Path) -> anyhow::Result<()> {
    let metadata = metadata_without_symlink(path)?;
    if !metadata.is_dir() {
        return Err(anyhow::anyhow!(
            "path is not a directory: {}",
            path.display()
        ));
    }
    Ok(())
}

fn ensure_parent_directory_without_symlink(path: &Path) -> anyhow::Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        ensure_directory_without_symlink(parent)?;
    }
    Ok(())
}

fn ensure_no_symlink_leaf(path: &Path) -> anyhow::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(anyhow::anyhow!(
            "symlinks are not exposed through shadox FUSE"
        )),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

fn open_regular_file_for_read(path: &Path) -> anyhow::Result<fs::File> {
    ensure_regular_file(path)?;
    Ok(OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?)
}

fn open_regular_file_for_write(path: &Path) -> anyhow::Result<fs::File> {
    ensure_regular_file(path)?;
    Ok(OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?)
}

fn sync_regular_file_no_follow(path: &Path) -> anyhow::Result<()> {
    match open_regular_file_for_read(path) {
        Ok(file) => Ok(file.sync_all()?),
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied) =>
        {
            Ok(open_regular_file_for_write(path)?.sync_all()?)
        }
        Err(error) => Err(error),
    }
}

fn creation_mode(mode: u32, umask: u32) -> u32 {
    chmod_mode(mode & !umask)
}

fn chmod_mode(mode: u32) -> u32 {
    mode & 0o7777
}

fn create_new_regular_file_no_follow(
    path: &Path,
    mode: u32,
    umask: u32,
) -> anyhow::Result<fs::File> {
    ensure_parent_directory_without_symlink(path)?;
    ensure_no_symlink_leaf(path)?;
    let mode = creation_mode(mode, umask);
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    file.set_permissions(fs::Permissions::from_mode(mode))?;
    Ok(file)
}

fn create_directory_no_follow(path: &Path, mode: u32, umask: u32) -> anyhow::Result<()> {
    ensure_parent_directory_without_symlink(path)?;
    ensure_no_symlink_leaf(path)?;
    let mode = creation_mode(mode, umask);
    fs::DirBuilder::new().mode(mode).create(path)?;
    ensure_directory_without_symlink(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(())
}

fn remove_empty_directory_no_follow(path: &Path) -> anyhow::Result<()> {
    ensure_directory_without_symlink(path)?;
    Ok(fs::remove_dir(path)?)
}

fn remove_regular_file_no_follow(path: &Path) -> anyhow::Result<()> {
    ensure_regular_file(path)?;
    Ok(fs::remove_file(path)?)
}

fn rename_path_no_follow(source: &Path, target: &Path, flags: RenameFlags) -> anyhow::Result<()> {
    validate_rename_flags(flags)?;
    metadata_without_symlink(source)?;
    ensure_parent_directory_without_symlink(target)?;
    ensure_no_symlink_leaf(target)?;
    if flags.contains(RenameFlags::RENAME_NOREPLACE) && path_exists_without_following(target)? {
        return Err(std::io::Error::from_raw_os_error(libc::EEXIST).into());
    }
    Ok(fs::rename(source, target)?)
}

fn validate_rename_flags(flags: RenameFlags) -> anyhow::Result<()> {
    let known =
        RenameFlags::RENAME_NOREPLACE | RenameFlags::RENAME_EXCHANGE | RenameFlags::RENAME_WHITEOUT;
    let unknown = flags.bits() & !known.bits();
    if unknown != 0 {
        return Err(anyhow::anyhow!(
            "unsupported FUSE rename flags: 0x{unknown:x}"
        ));
    }
    if flags.intersects(RenameFlags::RENAME_EXCHANGE | RenameFlags::RENAME_WHITEOUT) {
        return Err(anyhow::anyhow!("unsupported FUSE rename flags: {flags}"));
    }
    Ok(())
}

fn path_exists_without_following(path: &Path) -> anyhow::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn file_kind(metadata: &fs::Metadata) -> anyhow::Result<FileType> {
    if metadata.file_type().is_symlink() {
        return Err(anyhow::anyhow!(
            "symlinks are not exposed through shadox FUSE"
        ));
    }
    FileType::from_std(metadata.file_type()).ok_or_else(|| anyhow::anyhow!("unsupported file type"))
}

fn relative_to_string(path: &Path) -> String {
    path.components()
        .filter_map(|component| match component {
            std::path::Component::Normal(value) => Some(value.to_string_lossy().to_string()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn unsupported_posix_errno() -> Errno {
    Errno::from_i32(libc::EOPNOTSUPP)
}

fn errno_for_error(error: &anyhow::Error) -> Errno {
    if let Some(error) = error.downcast_ref::<std::io::Error>() {
        return errno_for_io_error(error);
    }
    let message = error.to_string();
    if message.contains("symlinks are not exposed") {
        Errno::from_i32(libc::ELOOP)
    } else if message.contains("unsupported FUSE rename flags") {
        Errno::from_i32(libc::EOPNOTSUPP)
    } else if message.contains("single path component")
        || message.contains("parent components")
        || message.contains("must not be empty")
    {
        Errno::from_i32(libc::EINVAL)
    } else if message.contains("unknown inode") {
        Errno::ENOENT
    } else if message.contains("path is not a regular file") {
        Errno::EISDIR
    } else if message.contains("path is not a directory") {
        Errno::from_i32(libc::ENOTDIR)
    } else {
        Errno::EIO
    }
}

fn errno_for_io_error(error: &std::io::Error) -> Errno {
    if let Some(raw) = error.raw_os_error() {
        return Errno::from_i32(raw);
    }
    match error.kind() {
        std::io::ErrorKind::NotFound => Errno::ENOENT,
        std::io::ErrorKind::PermissionDenied => Errno::EACCES,
        std::io::ErrorKind::AlreadyExists => Errno::from_i32(libc::EEXIST),
        std::io::ErrorKind::InvalidInput => Errno::from_i32(libc::EINVAL),
        std::io::ErrorKind::DirectoryNotEmpty => Errno::from_i32(libc::ENOTEMPTY),
        std::io::ErrorKind::NotADirectory => Errno::from_i32(libc::ENOTDIR),
        std::io::ErrorKind::IsADirectory => Errno::EISDIR,
        _ => Errno::EIO,
    }
}

fn reply_from_unit(result: anyhow::Result<()>, reply: ReplyEmpty) {
    match result {
        Ok(()) => reply.ok(),
        Err(error) => reply.error(errno_for_error(&error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::tempdir;

    const PROCESS_UMASK_CHILD_ENV: &str = "SHADOX_FUSE_ADAPTER_PROCESS_UMASK_CHILD";

    #[test]
    fn file_attr_rejects_symlink_leaf_without_following_target() {
        let dir = tempdir().unwrap();
        let outside = dir.path().join("outside.txt");
        let link = dir.path().join("link.txt");
        fs::write(&outside, "outside").unwrap();
        symlink(&outside, &link).unwrap();

        let error = file_attr(INodeNo(2), &link).unwrap_err();

        assert!(error.to_string().contains("symlinks are not exposed"));
    }

    #[test]
    fn file_attr_accepts_regular_file() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("file.txt");
        fs::write(&file, "payload").unwrap();

        let attr = file_attr(INodeNo(2), &file).unwrap();
        let metadata = metadata_without_symlink(&file).unwrap();

        assert_eq!(attr.kind, FileType::RegularFile);
        assert_eq!(attr.size, 7);
        assert_eq!(attr.ctime, metadata_change_time(&metadata));
    }

    #[test]
    fn system_time_from_unix_parts_handles_negative_seconds_with_nanos() {
        let time = system_time_from_unix_parts(-1, 500_000_000);

        assert_eq!(
            SystemTime::UNIX_EPOCH.duration_since(time).unwrap(),
            Duration::from_millis(500)
        );
    }

    #[test]
    fn ensure_safe_child_name_accepts_single_component() {
        ensure_safe_child_name(OsStr::new("file.txt")).unwrap();
    }

    #[test]
    fn ensure_safe_child_name_rejects_path_components() {
        for name in [
            OsStr::new(""),
            OsStr::new("."),
            OsStr::new(".."),
            OsStr::new("dir/file.txt"),
            OsStr::new("/absolute"),
        ] {
            let error = ensure_safe_child_name(name).unwrap_err();
            assert!(
                error.to_string().contains("single path component"),
                "{error:?}"
            );
        }
    }

    #[test]
    fn chmod_mode_strips_file_type_bits_and_keeps_permission_bits() {
        assert_eq!(chmod_mode(0o100755), 0o755);
        assert_eq!(chmod_mode(0o40755), 0o755);
        assert_eq!(chmod_mode(0o104755), 0o4755);
    }

    #[test]
    fn errno_for_error_preserves_raw_os_errno() {
        let error: anyhow::Error = std::io::Error::from_raw_os_error(libc::EEXIST).into();

        assert_eq!(errno_for_error(&error).code(), libc::EEXIST);
    }

    #[test]
    fn errno_for_error_maps_common_io_error_kinds() {
        let not_found: anyhow::Error =
            std::io::Error::new(std::io::ErrorKind::NotFound, "missing").into();
        let invalid: anyhow::Error =
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "bad").into();

        assert_eq!(errno_for_error(&not_found).code(), libc::ENOENT);
        assert_eq!(errno_for_error(&invalid).code(), libc::EINVAL);
    }

    #[test]
    fn errno_for_error_maps_fuse_guardrail_errors() {
        let symlink = anyhow::anyhow!("symlinks are not exposed through shadox FUSE");
        let bad_name = anyhow::anyhow!("FUSE child name must be a single path component");
        let unsupported_rename = anyhow::anyhow!("unsupported FUSE rename flags: 2");

        assert_eq!(errno_for_error(&symlink).code(), libc::ELOOP);
        assert_eq!(errno_for_error(&bad_name).code(), libc::EINVAL);
        assert_eq!(
            errno_for_error(&unsupported_rename).code(),
            libc::EOPNOTSUPP
        );
    }

    #[test]
    fn unsupported_posix_errno_uses_eopnotsupp() {
        assert_eq!(unsupported_posix_errno().code(), libc::EOPNOTSUPP);
    }

    #[test]
    fn create_new_regular_file_no_follow_rejects_symlink_leaf() {
        let dir = tempdir().unwrap();
        let outside = dir.path().join("outside.txt");
        let link = dir.path().join("link.txt");
        fs::write(&outside, "outside").unwrap();
        symlink(&outside, &link).unwrap();

        let error = create_new_regular_file_no_follow(&link, 0o666, 0).unwrap_err();

        assert!(error.to_string().contains("symlinks are not exposed"));
        assert_eq!(fs::read_to_string(&outside).unwrap(), "outside");
    }

    #[test]
    fn create_new_regular_file_no_follow_rejects_symlink_ancestor() {
        let dir = tempdir().unwrap();
        let outside = dir.path().join("outside");
        let link = dir.path().join("link");
        fs::create_dir(&outside).unwrap();
        symlink(&outside, &link).unwrap();

        let error =
            create_new_regular_file_no_follow(&link.join("created.txt"), 0o666, 0).unwrap_err();

        assert!(error.to_string().contains("symlinks are not exposed"));
        assert!(!outside.join("created.txt").exists());
    }

    #[test]
    fn create_new_regular_file_no_follow_rejects_existing_file() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("target.txt");
        fs::write(&target, "keep").unwrap();

        let error = create_new_regular_file_no_follow(&target, 0o666, 0).unwrap_err();

        assert_eq!(
            error
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind),
            Some(std::io::ErrorKind::AlreadyExists)
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "keep");
    }

    #[test]
    fn create_new_regular_file_no_follow_applies_mode_and_umask() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("target.txt");

        create_new_regular_file_no_follow(&target, 0o764, 0o027).unwrap();

        assert_eq!(fs::metadata(&target).unwrap().mode() & 0o777, 0o740);
    }

    #[test]
    fn create_no_follow_applies_exact_modes_after_process_umask() {
        if let Some(root) = std::env::var_os(PROCESS_UMASK_CHILD_ENV) {
            run_create_no_follow_process_umask_child(Path::new(&root));
            return;
        }

        let dir = tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("create_no_follow_applies_exact_modes_after_process_umask")
            .arg("--nocapture")
            .env(PROCESS_UMASK_CHILD_ENV, dir.path())
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "child test failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::metadata(dir.path().join("created.txt")).unwrap().mode() & 0o777,
            0o664
        );
        assert_eq!(
            fs::metadata(dir.path().join("created-dir")).unwrap().mode() & 0o777,
            0o775
        );
    }

    fn run_create_no_follow_process_umask_child(root: &Path) {
        let previous = unsafe { libc::umask(0o077) };
        let result = (|| {
            let file = create_new_regular_file_no_follow(&root.join("created.txt"), 0o664, 0o000)?;
            drop(file);
            create_directory_no_follow(&root.join("created-dir"), 0o775, 0o000)?;
            anyhow::Ok(())
        })();
        unsafe {
            libc::umask(previous);
        }
        result.unwrap();
    }

    #[test]
    fn open_regular_file_for_write_rejects_symlink_leaf() {
        let dir = tempdir().unwrap();
        let outside = dir.path().join("outside.txt");
        let link = dir.path().join("link.txt");
        fs::write(&outside, "outside").unwrap();
        symlink(&outside, &link).unwrap();

        let error = open_regular_file_for_write(&link).unwrap_err();

        assert!(error.to_string().contains("symlinks are not exposed"));
        assert_eq!(fs::read_to_string(&outside).unwrap(), "outside");
    }

    #[test]
    fn open_regular_file_for_write_rejects_symlink_ancestor() {
        let dir = tempdir().unwrap();
        let outside = dir.path().join("outside");
        let link = dir.path().join("link");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("target.txt"), "outside").unwrap();
        symlink(&outside, &link).unwrap();

        let error = open_regular_file_for_write(&link.join("target.txt")).unwrap_err();

        assert!(error.to_string().contains("symlinks are not exposed"));
        assert_eq!(
            fs::read_to_string(outside.join("target.txt")).unwrap(),
            "outside"
        );
    }

    #[test]
    fn open_regular_file_for_read_rejects_symlink_leaf() {
        let dir = tempdir().unwrap();
        let outside = dir.path().join("outside.txt");
        let link = dir.path().join("link.txt");
        fs::write(&outside, "outside").unwrap();
        symlink(&outside, &link).unwrap();

        let error = open_regular_file_for_read(&link).unwrap_err();

        assert!(error.to_string().contains("symlinks are not exposed"));
    }

    #[test]
    fn sync_regular_file_no_follow_accepts_write_only_file() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("write-only.txt");
        fs::write(&file, "payload").unwrap();
        let mut permissions = fs::metadata(&file).unwrap().permissions();
        permissions.set_mode(0o200);
        fs::set_permissions(&file, permissions).unwrap();

        sync_regular_file_no_follow(&file).unwrap();
    }

    #[test]
    fn sync_regular_file_no_follow_rejects_symlink_leaf() {
        let dir = tempdir().unwrap();
        let outside = dir.path().join("outside.txt");
        let link = dir.path().join("link.txt");
        fs::write(&outside, "outside").unwrap();
        symlink(&outside, &link).unwrap();

        let error = sync_regular_file_no_follow(&link).unwrap_err();

        assert!(error.to_string().contains("symlinks are not exposed"));
    }

    #[test]
    fn create_directory_no_follow_rejects_existing_directory() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("target");
        fs::create_dir(&target).unwrap();

        let error = create_directory_no_follow(&target, 0o777, 0).unwrap_err();

        assert_eq!(
            error
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind),
            Some(std::io::ErrorKind::AlreadyExists)
        );
        assert!(target.is_dir());
    }

    #[test]
    fn create_directory_no_follow_rejects_symlink_leaf() {
        let dir = tempdir().unwrap();
        let outside = dir.path().join("outside");
        let link = dir.path().join("link");
        fs::create_dir(&outside).unwrap();
        symlink(&outside, &link).unwrap();

        let error = create_directory_no_follow(&link, 0o777, 0).unwrap_err();

        assert!(error.to_string().contains("symlinks are not exposed"));
        assert!(outside.is_dir());
    }

    #[test]
    fn create_directory_no_follow_rejects_symlink_ancestor() {
        let dir = tempdir().unwrap();
        let outside = dir.path().join("outside");
        let link = dir.path().join("link");
        fs::create_dir(&outside).unwrap();
        symlink(&outside, &link).unwrap();

        let error = create_directory_no_follow(&link.join("created"), 0o777, 0).unwrap_err();

        assert!(error.to_string().contains("symlinks are not exposed"));
        assert!(!outside.join("created").exists());
    }

    #[test]
    fn create_directory_no_follow_applies_mode_and_umask() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("target");

        create_directory_no_follow(&target, 0o775, 0o022).unwrap();

        assert_eq!(fs::metadata(&target).unwrap().mode() & 0o777, 0o755);
    }

    #[test]
    fn ensure_directory_without_symlink_rejects_symlink_ancestor() {
        let dir = tempdir().unwrap();
        let outside = dir.path().join("outside");
        let link = dir.path().join("link");
        fs::create_dir(&outside).unwrap();
        fs::create_dir(outside.join("child")).unwrap();
        symlink(&outside, &link).unwrap();

        let error = ensure_directory_without_symlink(&link.join("child")).unwrap_err();

        assert!(error.to_string().contains("symlinks are not exposed"));
    }

    #[test]
    fn remove_empty_directory_no_follow_rejects_non_empty_directory() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("target");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("child.txt"), "keep").unwrap();

        let error = remove_empty_directory_no_follow(&target).unwrap_err();

        assert_eq!(
            error
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind),
            Some(std::io::ErrorKind::DirectoryNotEmpty)
        );
        assert_eq!(
            fs::read_to_string(target.join("child.txt")).unwrap(),
            "keep"
        );
    }

    #[test]
    fn remove_empty_directory_no_follow_rejects_symlink_leaf() {
        let dir = tempdir().unwrap();
        let outside = dir.path().join("outside");
        let link = dir.path().join("link");
        fs::create_dir(&outside).unwrap();
        symlink(&outside, &link).unwrap();

        let error = remove_empty_directory_no_follow(&link).unwrap_err();

        assert!(error.to_string().contains("symlinks are not exposed"));
        assert!(outside.is_dir());
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn remove_empty_directory_no_follow_rejects_regular_file() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("file.txt");
        fs::write(&file, "payload").unwrap();

        let error = remove_empty_directory_no_follow(&file).unwrap_err();

        assert!(error.to_string().contains("path is not a directory"));
        assert_eq!(fs::read_to_string(&file).unwrap(), "payload");
    }

    #[test]
    fn remove_regular_file_no_follow_rejects_symlink_leaf() {
        let dir = tempdir().unwrap();
        let outside = dir.path().join("outside.txt");
        let link = dir.path().join("link.txt");
        fs::write(&outside, "outside").unwrap();
        symlink(&outside, &link).unwrap();

        let error = remove_regular_file_no_follow(&link).unwrap_err();

        assert!(error.to_string().contains("symlinks are not exposed"));
        assert_eq!(fs::read_to_string(&outside).unwrap(), "outside");
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn remove_regular_file_no_follow_rejects_symlink_ancestor() {
        let dir = tempdir().unwrap();
        let outside = dir.path().join("outside");
        let link = dir.path().join("link");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("target.txt"), "outside").unwrap();
        symlink(&outside, &link).unwrap();

        let error = remove_regular_file_no_follow(&link.join("target.txt")).unwrap_err();

        assert!(error.to_string().contains("symlinks are not exposed"));
        assert_eq!(
            fs::read_to_string(outside.join("target.txt")).unwrap(),
            "outside"
        );
    }

    #[test]
    fn rename_path_no_follow_rejects_symlink_source_leaf() {
        let dir = tempdir().unwrap();
        let outside = dir.path().join("outside.txt");
        let link = dir.path().join("link.txt");
        let target = dir.path().join("target.txt");
        fs::write(&outside, "outside").unwrap();
        symlink(&outside, &link).unwrap();

        let error = rename_path_no_follow(&link, &target, RenameFlags::empty()).unwrap_err();

        assert!(error.to_string().contains("symlinks are not exposed"));
        assert!(!target.exists());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "outside");
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn rename_path_no_follow_rejects_symlink_source_ancestor() {
        let dir = tempdir().unwrap();
        let outside = dir.path().join("outside");
        let link = dir.path().join("link");
        let target = dir.path().join("target.txt");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("source.txt"), "outside").unwrap();
        symlink(&outside, &link).unwrap();

        let error = rename_path_no_follow(&link.join("source.txt"), &target, RenameFlags::empty())
            .unwrap_err();

        assert!(error.to_string().contains("symlinks are not exposed"));
        assert!(!target.exists());
        assert_eq!(
            fs::read_to_string(outside.join("source.txt")).unwrap(),
            "outside"
        );
    }

    #[test]
    fn rename_path_no_follow_rejects_symlink_target_leaf() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("source.txt");
        let outside = dir.path().join("outside.txt");
        let link = dir.path().join("link.txt");
        fs::write(&source, "source").unwrap();
        fs::write(&outside, "outside").unwrap();
        symlink(&outside, &link).unwrap();

        let error = rename_path_no_follow(&source, &link, RenameFlags::empty()).unwrap_err();

        assert!(error.to_string().contains("symlinks are not exposed"));
        assert_eq!(fs::read_to_string(&source).unwrap(), "source");
        assert_eq!(fs::read_to_string(&outside).unwrap(), "outside");
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn rename_path_no_follow_replaces_existing_target_by_default() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("source.txt");
        let target = dir.path().join("target.txt");
        fs::write(&source, "source").unwrap();
        fs::write(&target, "target").unwrap();

        rename_path_no_follow(&source, &target, RenameFlags::empty()).unwrap();

        assert!(!source.exists());
        assert_eq!(fs::read_to_string(&target).unwrap(), "source");
    }

    #[test]
    fn rename_path_no_follow_honors_noreplace_flag() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("source.txt");
        let target = dir.path().join("target.txt");
        fs::write(&source, "source").unwrap();
        fs::write(&target, "target").unwrap();

        let error =
            rename_path_no_follow(&source, &target, RenameFlags::RENAME_NOREPLACE).unwrap_err();

        assert_eq!(
            error
                .downcast_ref::<std::io::Error>()
                .and_then(std::io::Error::raw_os_error),
            Some(libc::EEXIST)
        );
        assert_eq!(fs::read_to_string(&source).unwrap(), "source");
        assert_eq!(fs::read_to_string(&target).unwrap(), "target");
    }

    #[test]
    fn rename_path_no_follow_rejects_unsupported_exchange_flag() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("source.txt");
        let target = dir.path().join("target.txt");
        fs::write(&source, "source").unwrap();
        fs::write(&target, "target").unwrap();

        let error =
            rename_path_no_follow(&source, &target, RenameFlags::RENAME_EXCHANGE).unwrap_err();

        assert!(error.to_string().contains("unsupported FUSE rename flags"));
        assert_eq!(fs::read_to_string(&source).unwrap(), "source");
        assert_eq!(fs::read_to_string(&target).unwrap(), "target");
    }

    #[test]
    fn inode_table_forgets_directory_subtree() {
        let mut table = InodeTable::default();
        let next_ino = AtomicU64::new(2);
        let dir = table.remember_path(PathBuf::from("dir"), &next_ino);
        let child = table.remember_path(PathBuf::from("dir/file.txt"), &next_ino);
        let sibling = table.remember_path(PathBuf::from("sibling.txt"), &next_ino);

        table.forget_subtree(Path::new("dir"));

        assert!(!table.by_path.contains_key(Path::new("dir")));
        assert!(!table.by_path.contains_key(Path::new("dir/file.txt")));
        assert!(!table.by_ino.contains_key(&dir));
        assert!(!table.by_ino.contains_key(&child));
        assert_eq!(table.by_path.get(Path::new("sibling.txt")), Some(&sibling));
        assert_eq!(
            table.by_ino.get(&sibling).map(PathBuf::as_path),
            Some(Path::new("sibling.txt"))
        );
    }

    #[test]
    fn inode_table_parent_ino_tracks_direct_parent() {
        let mut table = InodeTable::default();
        let next_ino = AtomicU64::new(2);
        table.by_ino.insert(ROOT_INO, PathBuf::new());
        table.by_path.insert(PathBuf::new(), ROOT_INO);
        let dir = table.remember_path(PathBuf::from("dir"), &next_ino);
        let child_dir = table.remember_path(PathBuf::from("dir/child"), &next_ino);

        assert_eq!(table.parent_ino_for(Path::new("dir"), &next_ino), ROOT_INO);
        assert_eq!(table.parent_ino_for(Path::new("dir/child"), &next_ino), dir);
        assert_eq!(
            table.parent_ino_for(Path::new("dir/child/file.txt"), &next_ino),
            child_dir
        );
    }

    #[test]
    fn inode_table_moves_directory_subtree_and_drops_target_stale_paths() {
        let mut table = InodeTable::default();
        let next_ino = AtomicU64::new(2);
        let dir = table.remember_path(PathBuf::from("dir"), &next_ino);
        let child = table.remember_path(PathBuf::from("dir/file.txt"), &next_ino);
        let stale = table.remember_path(PathBuf::from("moved/old.txt"), &next_ino);

        table.move_subtree(Path::new("dir"), Path::new("moved"));

        assert!(!table.by_path.contains_key(Path::new("dir")));
        assert!(!table.by_path.contains_key(Path::new("dir/file.txt")));
        assert!(!table.by_path.contains_key(Path::new("moved/old.txt")));
        assert!(!table.by_ino.contains_key(&stale));
        assert_eq!(table.by_path.get(Path::new("moved")), Some(&dir));
        assert_eq!(table.by_path.get(Path::new("moved/file.txt")), Some(&child));
        assert_eq!(
            table.by_ino.get(&dir).map(PathBuf::as_path),
            Some(Path::new("moved"))
        );
        assert_eq!(
            table.by_ino.get(&child).map(PathBuf::as_path),
            Some(Path::new("moved/file.txt"))
        );
    }
}
