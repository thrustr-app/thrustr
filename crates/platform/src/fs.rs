use cap_std::fs::Dir;
use std::{borrow::Cow, fs::File, io, iter, path::Path};

#[cfg(windows)]
pub use nt::{Disposition, open_file_beneath};

pub fn to_windows_plain_name(name: &str) -> Cow<'_, str> {
    if is_windows_plain_name(name) {
        return Cow::Borrowed(name);
    }

    let kept = name.trim_end_matches(['.', ' ']);
    let mut plain = String::with_capacity(name.len() + 1);
    plain.extend(
        kept.chars()
            .map(|c| if is_windows_reserved_char(c) { '_' } else { c }),
    );
    plain.extend(iter::repeat_n('_', name.len() - kept.len()));
    if is_windows_device_name(&plain) {
        plain.insert(0, '_');
    }
    Cow::Owned(plain)
}

pub fn is_windows_plain_name(name: &str) -> bool {
    !name.is_empty()
        && !name.ends_with(['.', ' '])
        && !name.contains(is_windows_reserved_char)
        && !is_windows_device_name(name)
}

pub fn is_windows_device_name(name: &str) -> bool {
    let stem = name.split_once('.').map_or(name, |(stem, _)| stem);
    let stem = stem.trim_end_matches(' ');
    let (prefix, rest) = stem.split_at_checked(3).unwrap_or_default();
    let is = |device: &str| prefix.eq_ignore_ascii_case(device);

    let mut rest = rest.chars();
    match (rest.next(), rest.next()) {
        (None, _) => is("CON") || is("PRN") || is("AUX") || is("NUL"),
        (Some('0'..='9' | '¹' | '²' | '³'), None) => is("COM") || is("LPT"),
        _ => false,
    }
}

fn is_windows_reserved_char(c: char) -> bool {
    c < ' ' || r#"<>:"/\|?*"#.contains(c)
}

/// Opens the dir at `path` in `root`, creating it and what's missing.
/// Fails if anything on the way is a symlink, so it never leaves `root`.
pub fn create_dir_beneath(root: &Dir, path: &Path) -> io::Result<Dir> {
    #[cfg(windows)]
    {
        if path.as_os_str().is_empty() {
            return root.try_clone();
        }
        nt::create_dir_beneath(root, utf8(path)?).map(Dir::from_std_file)
    }
    #[cfg(unix)]
    {
        unix::create_dir_beneath(root, path)
    }
}

/// Creates the file at `path` in `dir` for writing, truncating it if it's
/// there. Fails if a dir on the way is a symlink, so it never leaves `dir`.
/// On Unix, a symlink at `path` itself is replaced, never followed.
pub fn create_file_beneath(dir: &Dir, path: &Path) -> io::Result<File> {
    #[cfg(windows)]
    {
        let path = utf8(path)?;
        open_file_beneath(dir, path, false, true, Disposition::TruncateOrCreate)
    }
    #[cfg(unix)]
    {
        unix::create_file_beneath(dir, path)
    }
}

#[cfg(windows)]
fn utf8(path: &Path) -> io::Result<&str> {
    path.to_str()
        .ok_or_else(|| io::ErrorKind::InvalidInput.into())
}

#[cfg_attr(not(unix), expect(unused_variables))]
pub fn create_symlink_beneath(root: &Dir, path: &Path, target: &str) -> io::Result<Linked> {
    if !is_contained_symlink_target(target) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the symlink could point outside its dir",
        ));
    }

    #[cfg(unix)]
    {
        unix::create_symlink_beneath(root, path, target)
    }
    #[cfg(not(unix))]
    {
        Ok(Linked::Unsupported)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Linked {
    Created,
    Blocked,
    Unsupported,
}

pub fn is_contained_symlink_target(target: &str) -> bool {
    !target.is_empty()
        && !target.starts_with(['/', '\\'])
        && !target.contains('\0')
        && !(cfg!(windows) && target.contains(':'))
        && target.split(['/', '\\']).all(|part| part != "..")
}

/// Writes all of `data` at the given offset or at the end of the file.
/// On Unix, appending may temporarily enable append mode, so don't write
/// to the same file meanwhile.
pub fn write_at(file: &File, at: At, data: &[u8]) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        match at {
            At::Offset(offset) => file.write_all_at(data, offset),
            At::End => unix::append(file, data),
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        // Windows writes at the end or the cursor at offsets past the largest.
        at.check_fits(data.len())?;

        let mut written = 0;
        while written < data.len() {
            let offset = match at.after(written) {
                At::Offset(offset) => offset,
                At::End => u64::MAX,
            };
            match file.seek_write(&data[written..], offset)? {
                0 => return Err(io::ErrorKind::WriteZero.into()),
                len => written += len,
            }
        }

        Ok(())
    }
}

pub fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        loop {
            match file.read_at(buf, offset) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                result => return result,
            }
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        // Windows reads at the cursor at an offset past the largest.
        if offset > MAX_OFFSET {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        file.seek_read(buf, offset)
    }
}

const MAX_OFFSET: u64 = i64::MAX as u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum At {
    Offset(u64),
    End,
}

impl At {
    pub fn after(self, len: usize) -> Self {
        match self {
            Self::Offset(offset) => Self::Offset(offset + len as u64),
            Self::End => Self::End,
        }
    }

    /// Fails if `len` bytes written here would end past the largest file
    /// offset.
    pub fn check_fits(self, len: usize) -> io::Result<()> {
        match self {
            Self::Offset(offset) if offset > MAX_OFFSET - len as u64 => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "write past the largest file offset",
            )),
            _ => Ok(()),
        }
    }
}

/// Identifies an open file across descriptors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileId {
    device: u64,
    index: u64,
}

impl FileId {
    pub fn of(file: &File) -> io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let metadata = file.metadata()?;
            Ok(Self {
                device: metadata.dev(),
                index: metadata.ino(),
            })
        }
        #[cfg(windows)]
        {
            let info = winapi_util::file::information(file)?;
            Ok(Self {
                device: info.volume_serial_number(),
                index: info.file_index(),
            })
        }
    }
}

#[cfg_attr(not(unix), expect(unused_variables))]
pub fn make_executable(file: &File) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = file.metadata()?.permissions();
        let mode = permissions.mode();
        permissions.set_mode(mode | (mode & 0o444) >> 2);
        file.set_permissions(permissions)?;
    }
    Ok(())
}

#[cfg(unix)]
mod unix {
    use super::Linked;
    use cap_std::fs::Dir;
    use rustix::{
        fd::{AsFd, BorrowedFd, OwnedFd},
        fs::{AtFlags, Mode, OFlags, mkdirat, openat, readlinkat, symlinkat, unlinkat},
        io::Errno,
    };
    use std::{
        ffi::OsStr,
        fs::File,
        io,
        path::{Component, Path},
    };

    const DIR_FLAGS: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);
    const FILE_FLAGS: OFlags = OFlags::WRONLY
        .union(OFlags::CREATE)
        .union(OFlags::TRUNC)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);
    const DIR_MODE: Mode = Mode::from_raw_mode(0o777);
    const FILE_MODE: Mode = Mode::from_raw_mode(0o666);

    pub fn create_dir_beneath(root: &Dir, path: &Path) -> io::Result<Dir> {
        let names = names(path)?;
        match open_dir(root.as_fd(), path, &names, true).map_err(walk_error)? {
            Some(dir) => Ok(Dir::from_std_file(File::from(dir))),
            None => root.try_clone(),
        }
    }

    pub fn create_file_beneath(dir: &Dir, path: &Path) -> io::Result<File> {
        let (parents, name) = split_path(path)?;
        let parent = open_dir(dir.as_fd(), parent_of(path), &parents, false).map_err(walk_error)?;
        let at = parent.as_ref().map_or(dir.as_fd(), AsFd::as_fd);

        let file = match openat(at, name, FILE_FLAGS, FILE_MODE) {
            // A symlink is there. Like bsdtar, replace it rather than write
            // to whatever it points to.
            // TODO(macos): check that `O_NOFOLLOW` on a symlink fails with
            // `ELOOP` there too.
            Err(Errno::LOOP) => {
                unlinkat(at, name, AtFlags::empty())?;
                openat(at, name, FILE_FLAGS, FILE_MODE)?
            }
            opened => opened?,
        };
        Ok(File::from(file))
    }

    pub fn create_symlink_beneath(root: &Dir, path: &Path, target: &str) -> io::Result<Linked> {
        let (parents, name) = split_path(path)?;
        let parent = match open_dir(root.as_fd(), parent_of(path), &parents, true) {
            Ok(parent) => parent,
            Err(error) if is_not_a_dir(error) => return Ok(Linked::Blocked),
            Err(error) => return Err(error.into()),
        };
        let at = parent.as_ref().map_or(root.as_fd(), AsFd::as_fd);
        Ok(place_symlink(at, name, target)?)
    }

    fn split_path(path: &Path) -> io::Result<(Vec<&OsStr>, &OsStr)> {
        let mut names = names(path)?;
        let name = names
            .pop()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "the path is empty"))?;
        Ok((names, name))
    }

    fn names(path: &Path) -> io::Result<Vec<&OsStr>> {
        path.components()
            .filter(|component| *component != Component::CurDir)
            .map(|component| match component {
                Component::Normal(name) => Ok(name),
                _ => Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "the path isn't relative or has `..`",
                )),
            })
            .collect()
    }

    fn parent_of(path: &Path) -> &Path {
        path.parent().unwrap_or(Path::new(""))
    }

    fn open_dir(
        root: BorrowedFd<'_>,
        path: &Path,
        names: &[&OsStr],
        create: bool,
    ) -> rustix::io::Result<Option<OwnedFd>> {
        if names.is_empty() {
            return Ok(None);
        }

        #[cfg(target_os = "linux")]
        {
            use rustix::fs::{ResolveFlags, openat2};
            let resolve = ResolveFlags::BENEATH
                .union(ResolveFlags::NO_SYMLINKS)
                .union(ResolveFlags::NO_MAGICLINKS);
            match openat2(root, path, DIR_FLAGS, Mode::empty(), resolve) {
                Ok(dir) => return Ok(Some(dir)),
                Err(Errno::NOENT | Errno::NOSYS | Errno::PERM | Errno::INVAL) => {}
                Err(error) => return Err(error),
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = path;

        let mut dir: Option<OwnedFd> = None;
        for &name in names {
            let at = dir.as_ref().map_or(root, AsFd::as_fd);
            dir = Some(open_child(at, name, create)?);
        }
        Ok(dir)
    }

    fn open_child(dir: BorrowedFd<'_>, name: &OsStr, create: bool) -> rustix::io::Result<OwnedFd> {
        match openat(dir, name, DIR_FLAGS, Mode::empty()) {
            Err(Errno::NOENT) if create => {
                match mkdirat(dir, name, DIR_MODE) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(error) => return Err(error),
                }
                openat(dir, name, DIR_FLAGS, Mode::empty())
            }
            opened => opened,
        }
    }

    fn walk_error(error: Errno) -> io::Error {
        let kind = io::Error::from(error).kind();
        if error == Errno::LOOP {
            io::Error::new(kind, "a symlink is in the way")
        } else {
            error.into()
        }
    }

    // TODO(macos): check that `O_NOFOLLOW | O_DIRECTORY` on a symlink fails
    // with `ELOOP` there too.
    fn is_not_a_dir(error: Errno) -> bool {
        error == Errno::LOOP || error == Errno::NOTDIR
    }

    fn place_symlink(
        dir: BorrowedFd<'_>,
        name: &OsStr,
        target: &str,
    ) -> rustix::io::Result<Linked> {
        match symlinkat(target, dir, name) {
            Ok(()) => return Ok(Linked::Created),
            Err(Errno::EXIST) => {}
            Err(error) if is_unsupported(error) => return Ok(Linked::Unsupported),
            Err(error) => return Err(error),
        }

        match readlinkat(dir, name, Vec::new()) {
            Ok(existing) if existing.as_bytes() == target.as_bytes() => Ok(Linked::Created),
            Ok(_) => {
                unlinkat(dir, name, AtFlags::empty())?;
                match symlinkat(target, dir, name) {
                    Ok(()) => Ok(Linked::Created),
                    Err(Errno::EXIST) => Ok(Linked::Blocked),
                    Err(error) => Err(error),
                }
            }
            // Not a symlink.
            Err(Errno::INVAL) => Ok(Linked::Blocked),
            Err(error) => Err(error),
        }
    }

    // TODO(macos): check what `symlinkat` fails with on exFAT and FAT32
    // volumes, and on SMB shares.
    fn is_unsupported(error: Errno) -> bool {
        error == Errno::PERM || error == Errno::NOTSUP || error == Errno::OPNOTSUPP
    }

    #[cfg(target_os = "linux")]
    pub fn append(file: &File, mut data: &[u8]) -> io::Result<()> {
        use rustix::io::{ReadWriteFlags, pwritev2};
        while !data.is_empty() {
            match pwritev2(file, &[io::IoSlice::new(data)], 0, ReadWriteFlags::APPEND) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(written) => data = &data[written..],
                Err(Errno::INTR) => {}
                Err(Errno::NOSYS | Errno::NOTSUP) => return append_in_append_mode(file, data),
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    pub use append_in_append_mode as append;

    pub fn append_in_append_mode(file: &File, data: &[u8]) -> io::Result<()> {
        use rustix::fs::{fcntl_getfl, fcntl_setfl};
        use std::io::Write;

        let flags = fcntl_getfl(file)?;
        fcntl_setfl(file, flags | OFlags::APPEND)?;
        let written = (&mut &*file).write_all(data);
        fcntl_setfl(file, flags)?;
        written
    }
}

#[cfg(windows)]
mod nt {
    use super::is_windows_plain_name;
    use std::{
        fs::File,
        io,
        os::windows::io::{AsHandle, AsRawHandle, FromRawHandle},
        ptr,
    };
    use windows_sys::{
        Wdk::{
            Foundation::OBJECT_ATTRIBUTES,
            Storage::FileSystem::{
                FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_IF,
                FILE_OVERWRITE, FILE_OVERWRITE_IF, FILE_SYNCHRONOUS_IO_NONALERT, NtCreateFile,
            },
        },
        Win32::{
            Foundation::{
                ERROR_PATH_NOT_FOUND, GENERIC_READ, GENERIC_WRITE, OBJ_CASE_INSENSITIVE,
                OBJ_DONT_REPARSE, RtlNtStatusToDosError, UNICODE_STRING,
            },
            Storage::FileSystem::{
                FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
                FILE_SHARE_WRITE, FILE_TRAVERSE, SYNCHRONIZE,
            },
            System::IO::IO_STATUS_BLOCK,
        },
    };

    #[derive(Debug, Clone, Copy)]
    #[repr(u32)]
    pub enum Disposition {
        Open = FILE_OPEN,
        OpenOrCreate = FILE_OPEN_IF,
        CreateNew = FILE_CREATE,
        Truncate = FILE_OVERWRITE,
        TruncateOrCreate = FILE_OVERWRITE_IF,
    }

    /// Opens the file at `path` in `dir`. Fails if `path` isn't plain names
    /// joined by slashes, if anything on the way is a reparse point, or if
    /// it's a dir.
    pub fn open_file_beneath(
        dir: impl AsHandle,
        path: &str,
        read: bool,
        write: bool,
        disposition: Disposition,
    ) -> io::Result<File> {
        let mut access = SYNCHRONIZE | FILE_READ_ATTRIBUTES;
        if read {
            access |= GENERIC_READ;
        }
        if write {
            access |= GENERIC_WRITE;
        }

        let open = Open {
            access,
            disposition: disposition as u32,
            options: FILE_NON_DIRECTORY_FILE,
        };
        open.beneath(dir, path)
    }

    /// Like [`super::create_dir_beneath`] but in one system call when the
    /// parent exists.
    pub fn create_dir_beneath(dir: impl AsHandle, path: &str) -> io::Result<File> {
        let open = Open {
            access: SYNCHRONIZE | FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES,
            disposition: FILE_OPEN_IF,
            options: FILE_DIRECTORY_FILE,
        };
        let dir = dir.as_handle();
        match open.beneath(dir, path) {
            Err(error) if error.raw_os_error() == Some(ERROR_PATH_NOT_FOUND.cast_signed()) => {
                let Some((parent, _)) = path.rsplit_once(['/', '\\']) else {
                    return Err(error);
                };
                create_dir_beneath(dir, parent)?;
                open.beneath(dir, path)
            }
            opened => opened,
        }
    }

    struct Open {
        access: u32,
        disposition: u32,
        options: u32,
    }

    impl Open {
        fn beneath(&self, dir: impl AsHandle, path: &str) -> io::Result<File> {
            let mut wide = Vec::with_capacity(path.len());
            for part in path.split(['/', '\\']) {
                if !is_windows_plain_name(part) {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                if !wide.is_empty() {
                    wide.push(u16::from(b'\\'));
                }
                wide.extend(part.encode_utf16());
            }

            let len = u16::try_from(wide.len() * 2)
                .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
            let name = UNICODE_STRING {
                Length: len,
                MaximumLength: len,
                Buffer: wide.as_mut_ptr(),
            };
            let attributes = OBJECT_ATTRIBUTES {
                Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
                RootDirectory: dir.as_handle().as_raw_handle(),
                ObjectName: &name,
                Attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
                SecurityDescriptor: ptr::null(),
                SecurityQualityOfService: ptr::null(),
            };

            let mut handle = ptr::null_mut();
            let mut status_block = IO_STATUS_BLOCK::default();
            // SAFETY: the pointers are to locals that outlive the call and `dir`
            // stays open during it.
            let status = unsafe {
                NtCreateFile(
                    &mut handle,
                    self.access,
                    &attributes,
                    &mut status_block,
                    ptr::null(),
                    0,
                    // So an open file can't be removed or renamed.
                    match self.options & FILE_DIRECTORY_FILE {
                        0 => FILE_SHARE_READ | FILE_SHARE_WRITE,
                        _ => FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    },
                    self.disposition,
                    self.options | FILE_SYNCHRONOUS_IO_NONALERT,
                    ptr::null(),
                    0,
                )
            };
            if status < 0 {
                let code = unsafe { RtlNtStatusToDosError(status) };
                return Err(io::Error::from_raw_os_error(code.cast_signed()));
            }

            // SAFETY: the call succeeded so `handle` is an open handle nothing else owns.
            Ok(unsafe { File::from_raw_handle(handle) })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::link_dir;
    use cap_std::ambient_authority;
    use std::{
        fs::{self, OpenOptions},
        io::Write,
    };
    use tempfile::TempDir;

    #[track_caller]
    fn check_plain(name: &str, expected: bool) {
        assert_eq!(is_windows_plain_name(name), expected, "{name:?}");
    }

    #[test]
    fn ordinary_names_are_plain() {
        for name in [
            "a",
            "file.txt",
            "archive.tar.gz",
            ".hidden",
            " leading space",
            "inner space",
            "a..b",
            "console.txt",
            "名前",
        ] {
            check_plain(name, true);
        }
    }

    #[test]
    fn other_names_are_not_plain() {
        for name in [
            "",
            ".",
            "..",
            "...",
            "dot.",
            "space ",
            "both. ",
            "CON",
            "nul.txt",
            "com1 .log",
        ] {
            check_plain(name, false);
        }
    }

    #[test]
    fn reserved_characters_make_a_name_not_plain() {
        let reserved: Vec<char> = ('\0'..' ').chain(r#"<>:"/\|?*"#.chars()).collect();

        for c in '\0'..='\x7f' {
            check_plain(&format!("a{c}b"), !reserved.contains(&c));
        }
    }

    #[track_caller]
    fn check_made_plain(name: &str, expected: &str) {
        let plain = to_windows_plain_name(name);
        assert_eq!(plain, expected, "{name:?}");
        assert!(is_windows_plain_name(&plain), "{name:?} became {plain:?}");
    }

    #[test]
    fn plain_names_are_borrowed_as_they_are() {
        for name in ["file.txt", ".hidden", " leading space", "名前"] {
            check_made_plain(name, name);
            assert!(matches!(to_windows_plain_name(name), Cow::Borrowed(_)));
        }
    }

    #[test]
    fn names_are_made_plain_the_way_7_zip_does() {
        for (name, expected) in [
            ("Kenzu: Shadow and Light", "Kenzu_ Shadow and Light"),
            ("what?*", "what__"),
            ("trailing space ", "trailing space_"),
            ("dots..", "dots__"),
            ("both. ", "both__"),
            (".", "_"),
            ("..", "__"),
            ("CON", "_CON"),
            ("nul.txt", "_nul.txt"),
            ("com1 .log", "_com1 .log"),
            ("CON.", "CON_"),
            ("CON:", "CON_"),
            ("a\tb\r", "a_b_"),
        ] {
            check_made_plain(name, expected);
        }
    }

    #[test]
    fn every_ascii_character_is_made_plain() {
        for c in '\0'..='\x7f' {
            for name in [format!("{c}"), format!("a{c}b"), format!("a{c}")] {
                let plain = to_windows_plain_name(&name);
                assert!(is_windows_plain_name(&plain), "{name:?} became {plain:?}");
            }
        }
    }

    #[track_caller]
    fn check_device(name: &str, expected: bool) {
        assert_eq!(is_windows_device_name(name), expected, "{name:?}");
    }

    #[test]
    fn device_names_match_in_any_case_and_with_any_extension() {
        let numbers = ('0'..='9').chain(['¹', '²', '³']);
        let numbered = numbers.flat_map(|n| [format!("COM{n}"), format!("LPT{n}")]);
        let devices = ["CON", "PRN", "AUX", "NUL"].map(String::from).into_iter();

        for device in devices.chain(numbered) {
            check_device(&device, true);
            check_device(&device.to_lowercase(), true);
            check_device(&format!("{device}.txt"), true);
            check_device(&format!("{device}.tar.gz"), true);
            check_device(&format!("{device} .txt"), true);
        }
    }

    #[test]
    fn other_names_are_not_devices() {
        for name in [
            "",
            ".",
            "..",
            ".con",
            "x.con",
            "console",
            "auxiliary",
            "nul_",
            "CO",
            "COM",
            "COM10",
            "LPT01",
            "COMa",
            "COM¹¹",
            "名前",
        ] {
            check_device(name, false);
        }
    }

    #[track_caller]
    fn open_dir(path: &Path) -> Dir {
        Dir::open_ambient_dir(path, ambient_authority()).unwrap()
    }

    #[track_caller]
    fn is_empty_dir(path: &Path) -> bool {
        fs::read_dir(path).unwrap().next().is_none()
    }

    #[test]
    fn creates_what_is_missing_beneath_a_dir() {
        let root = TempDir::new().unwrap();
        let path = root.path().join("a/b/file");
        fs::create_dir(root.path().join("a")).unwrap();

        let dir = create_dir_beneath(&open_dir(root.path()), Path::new("a/b")).unwrap();
        for contents in ["first", "2"] {
            let mut file = create_file_beneath(&dir, Path::new("file")).unwrap();
            file.write_all(contents.as_bytes()).unwrap();
        }

        assert_eq!(fs::read(path).unwrap(), b"2");
    }

    #[test]
    fn an_empty_path_is_the_dir_itself() {
        let root = TempDir::new().unwrap();

        let dir = create_dir_beneath(&open_dir(root.path()), Path::new("")).unwrap();
        create_file_beneath(&dir, Path::new("file")).unwrap();

        assert!(root.path().join("file").is_file());
    }

    #[track_caller]
    fn check_never_creates_through_a_link(root: &Path, target: &Path) {
        assert!(link_dir(target, &root.join("link")));
        let dir = open_dir(root);

        for path in ["link", "link/dir"] {
            assert!(create_dir_beneath(&dir, Path::new(path)).is_err(), "{path}");
        }
        assert!(create_file_beneath(&dir, Path::new("link/file")).is_err());

        assert!(is_empty_dir(target));
    }

    #[test]
    fn never_creates_through_a_link_out_of_the_dir() {
        let (root, outside) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        check_never_creates_through_a_link(root.path(), outside.path());
    }

    #[test]
    fn never_creates_through_a_link_inside_the_dir() {
        let root = TempDir::new().unwrap();
        let real = root.path().join("real");
        fs::create_dir(&real).unwrap();
        check_never_creates_through_a_link(root.path(), &real);
    }

    #[test]
    fn refuses_paths_that_could_leave_the_dir() {
        let root = TempDir::new().unwrap();
        let dir = open_dir(root.path());

        for path in ["../x", "a/../../x"] {
            assert!(create_dir_beneath(&dir, Path::new(path)).is_err(), "{path}");
            assert!(
                create_file_beneath(&dir, Path::new(path)).is_err(),
                "{path}"
            );
        }
    }

    #[track_caller]
    fn check_contained_target(target: &str, expected: bool) {
        assert_eq!(is_contained_symlink_target(target), expected, "{target:?}");
    }

    #[test]
    fn contained_symlink_targets_stay_beneath_the_link() {
        let mut contained = vec![
            "a",
            "a/b",
            "./a",
            ".",
            "..x",
            "x..",
            "a/..b/c",
            "Versions/Current/Electron Framework",
        ];
        if cfg!(unix) {
            contained.push("a:b");
        }
        for target in contained {
            check_contained_target(target, true);
        }
    }

    #[test]
    fn other_symlink_targets_could_leave() {
        let mut leaving = vec![
            "",
            "..",
            "../x",
            "a/..",
            "a/../b",
            "a/b/../../..",
            "a\\..\\b",
            "..\\x",
            "/etc/passwd",
            "\\x",
            "a\0b",
        ];
        if cfg!(windows) {
            leaving.extend(["C:x", "C:\\x", "a:b"]);
        }
        for target in leaving {
            check_contained_target(target, false);
        }
    }

    #[test]
    fn refuses_to_create_symlinks_that_could_leave() {
        let root = TempDir::new().unwrap();
        let dir = open_dir(root.path());

        for target in ["../x", "/etc", ""] {
            let error = create_symlink_beneath(&dir, Path::new("link"), target).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{target:?}");
        }
        assert!(is_empty_dir(root.path()));
    }

    #[cfg(windows)]
    #[test]
    fn symlinks_are_unsupported_on_windows() {
        let root = TempDir::new().unwrap();
        let linked = create_symlink_beneath(&open_dir(root.path()), Path::new("link"), "a");
        assert_eq!(linked.unwrap(), Linked::Unsupported);
        assert!(is_empty_dir(root.path()));
    }

    #[cfg(unix)]
    mod unix_symlinks {
        use super::*;
        use std::os::unix::fs::symlink;

        #[track_caller]
        fn create(root: &TempDir, path: &str, target: &str) -> Linked {
            create_symlink_beneath(&open_dir(root.path()), Path::new(path), target).unwrap()
        }

        #[track_caller]
        fn check_link(root: &TempDir, path: &str, target: &str) {
            let link = root.path().join(path);
            assert!(link.is_symlink(), "{path} isn't a symlink");
            assert_eq!(fs::read_link(link).unwrap(), Path::new(target), "{path}");
        }

        #[test]
        fn creates_symlinks_and_the_dirs_they_are_in() {
            let root = TempDir::new().unwrap();
            fs::create_dir_all(root.path().join("F/Versions/A")).unwrap();
            fs::write(root.path().join("F/Versions/A/Lib"), "lib").unwrap();

            assert_eq!(create(&root, "F/Versions/Current", "A"), Linked::Created);
            assert_eq!(
                create(&root, "F/Lib", "Versions/Current/Lib"),
                Linked::Created
            );
            assert_eq!(create(&root, "new/dirs/link", "x"), Linked::Created);

            check_link(&root, "F/Versions/Current", "A");
            check_link(&root, "new/dirs/link", "x");
            assert_eq!(fs::read(root.path().join("F/Lib")).unwrap(), b"lib");
        }

        #[test]
        fn creating_a_symlink_again_keeps_or_replaces_it() {
            let root = TempDir::new().unwrap();
            create(&root, "link", "a");

            assert_eq!(create(&root, "link", "a"), Linked::Created);
            check_link(&root, "link", "a");
            assert_eq!(create(&root, "link", "b"), Linked::Created);
            check_link(&root, "link", "b");
        }

        #[test]
        fn never_replaces_a_file_or_dir_with_a_symlink() {
            let root = TempDir::new().unwrap();
            fs::write(root.path().join("file"), "data").unwrap();
            fs::create_dir(root.path().join("dir")).unwrap();

            assert_eq!(create(&root, "file", "x"), Linked::Blocked);
            assert_eq!(create(&root, "dir", "x"), Linked::Blocked);

            assert_eq!(fs::read(root.path().join("file")).unwrap(), b"data");
            assert!(root.path().join("dir").is_dir());
        }

        #[test]
        fn never_creates_a_symlink_through_another() {
            let root = TempDir::new().unwrap();
            fs::create_dir(root.path().join("real")).unwrap();
            fs::write(root.path().join("file"), "data").unwrap();
            symlink("real", root.path().join("link")).unwrap();

            for path in ["link/x", "link/new/x", "file/x"] {
                assert_eq!(create(&root, path, "y"), Linked::Blocked, "{path}");
            }

            assert!(is_empty_dir(&root.path().join("real")));
        }

        #[test]
        fn a_new_file_replaces_a_symlink_without_following_it() {
            let root = TempDir::new().unwrap();
            fs::write(root.path().join("target"), "kept").unwrap();
            symlink("target", root.path().join("file")).unwrap();
            symlink("missing", root.path().join("dangling")).unwrap();

            for path in ["file", "dangling"] {
                let mut file =
                    create_file_beneath(&open_dir(root.path()), Path::new(path)).unwrap();
                file.write_all(b"new").unwrap();
                let path = root.path().join(path);
                assert!(!path.is_symlink(), "{}", path.display());
                assert_eq!(fs::read(path).unwrap(), b"new");
            }

            assert_eq!(fs::read(root.path().join("target")).unwrap(), b"kept");
            assert!(!root.path().join("missing").exists());
        }
    }

    #[track_caller]
    fn open_rw(path: &Path) -> File {
        OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)
            .unwrap()
    }

    #[test]
    fn the_same_file_has_the_same_id_through_any_descriptor() {
        let dir = TempDir::new().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        let id = |path| FileId::of(&open_rw(path)).unwrap();
        assert_eq!(id(&a), id(&a));
        assert_ne!(id(&a), id(&b));
    }

    #[track_caller]
    fn check_positioned_after_appends(append: impl Fn(&File, &[u8]) -> io::Result<()>) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("log");
        let file = open_rw(&path);
        append(&file, b"abc").unwrap();
        append(&file, b"de").unwrap();
        write_at(&file, At::Offset(0), b"X").unwrap();
        assert_eq!(fs::read(path).unwrap(), b"Xbcde");
    }

    #[test]
    fn positioned_writes_after_appends_land_in_place() {
        check_positioned_after_appends(|file, data| write_at(file, At::End, data));
        // The fallback for kernels without `RWF_APPEND`.
        #[cfg(unix)]
        check_positioned_after_appends(unix::append_in_append_mode);
    }

    #[test]
    fn appends_from_separate_calls_never_overwrite_each_other() {
        const APPENDS: usize = 5000;
        const LEN: usize = 16;
        const HEAD: &[u8] = b"head";
        let dir = TempDir::new().unwrap();
        let log = dir.path().join("log");
        fs::write(&log, HEAD).unwrap();

        std::thread::scope(|scope| {
            for byte in *b"ab" {
                let file = open_rw(&log);
                scope.spawn(move || {
                    for _ in 0..APPENDS {
                        write_at(&file, At::End, &[byte; LEN]).unwrap();
                    }
                });
            }
        });

        let log = fs::read(log).unwrap();
        let (head, appended) = log.split_at(HEAD.len());
        assert_eq!(head, HEAD);
        assert_eq!(appended.len(), 2 * APPENDS * LEN);
        for chunk in appended.chunks(LEN) {
            assert!(chunk.iter().all(|&b| b == chunk[0]), "torn append");
        }
    }

    #[test]
    fn offsets_past_the_largest_fail() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("file");
        let file = open_rw(&path);

        for offset in [u64::MAX, u64::MAX - 1, MAX_OFFSET + 1] {
            assert!(write_at(&file, At::Offset(offset), b"x").is_err());
            assert!(read_at(&file, &mut [0], offset).is_err());
        }

        assert_eq!(fs::read(path).unwrap(), b"");
    }

    #[cfg(unix)]
    #[track_caller]
    fn check_executable(mode: u32, expected: u32) {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("file");
        let file = open_rw(&path);

        file.set_permissions(fs::Permissions::from_mode(mode))
            .unwrap();
        make_executable(&file).unwrap();

        let actual = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(actual, expected, "{mode:o} became {actual:o}");
    }

    #[cfg(unix)]
    #[test]
    fn files_are_made_executable() {
        check_executable(0o644, 0o755);
        check_executable(0o640, 0o750);
        check_executable(0o600, 0o700);
        check_executable(0o200, 0o200);
        check_executable(0o755, 0o755);
    }
}
