use std::ffi::{CStr, CString};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

pub(super) const UNSAFE: &str = "[desktop input unavailable: unsafe input files]";

pub(super) struct Turn {
    lock: File,
    directory: File,
    human_name: CString,
    human: Option<File>,
    held: bool,
}

impl Turn {
    pub(super) fn open(display: u16) -> io::Result<Self> {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR").ok_or(io::ErrorKind::NotFound)?;
        Self::open_under(Path::new(&runtime), display)
    }

    pub(super) fn open_under(runtime: &Path, display: u16) -> io::Result<Self> {
        if !runtime.is_absolute() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let parent = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(runtime)?;
        let directory = c"agent-browser-desktop-input";
        if unsafe { libc::mkdirat(parent.as_raw_fd(), directory.as_ptr(), 0o700) } != 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(error);
            }
        }
        let directory = open_at(&parent, directory, libc::O_DIRECTORY, 0)?;
        check(&directory, libc::S_IFDIR | 0o700)?;
        let lock_name = CString::new(format!("display-{display}.lock")).unwrap();
        let lock = open_at(&directory, &lock_name, libc::O_CREAT | libc::O_RDWR, 0o600)?;
        check(&lock, libc::S_IFREG | 0o600)?;
        let human_name = CString::new(format!("display-{display}.human")).unwrap();
        let human = match open_at(&directory, &human_name, libc::O_RDWR, 0) {
            Ok(file) => {
                check(&file, libc::S_IFREG | 0o600)?;
                Some(file)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        Ok(Self {
            lock,
            directory,
            human_name,
            human,
            held: false,
        })
    }

    pub(super) fn touch(&mut self) -> io::Result<()> {
        if self.human.is_none() {
            let file = open_at(
                &self.directory,
                &self.human_name,
                libc::O_CREAT | libc::O_RDWR,
                0o600,
            )?;
            check(&file, libc::S_IFREG | 0o600)?;
            self.human = Some(file);
        }
        let human = self.human.as_ref().unwrap();
        let times = [
            libc::timespec {
                tv_sec: 0,
                tv_nsec: libc::UTIME_OMIT,
            },
            libc::timespec {
                tv_sec: 0,
                tv_nsec: libc::UTIME_NOW,
            },
        ];
        if unsafe { libc::futimens(human.as_raw_fd(), times.as_ptr()) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    pub(super) fn acquire(&mut self) -> io::Result<bool> {
        if self.held {
            return Ok(true);
        }
        if unsafe { libc::flock(self.lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            self.held = true;
            Ok(true)
        } else {
            match io::Error::last_os_error() {
                error
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    Ok(false)
                }
                error => Err(error),
            }
        }
    }

    pub(super) fn unlock(&mut self) {
        if self.held {
            unsafe { libc::flock(self.lock.as_raw_fd(), libc::LOCK_UN) };
            self.held = false;
        }
    }
}

fn open_at(parent: &File, name: &CStr, flags: i32, mode: libc::mode_t) -> io::Result<File> {
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
            mode,
        )
    };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

fn check(file: &File, mode: libc::mode_t) -> io::Result<()> {
    let metadata = file.metadata()?;
    if metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() != mode as u32
        || (metadata.is_file() && metadata.nlink() != 1)
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}
