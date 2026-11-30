//! Linux-only transport for the original Massive signup attempt.
//! Wire bytes and descriptor numbers supply no launch or browser authority.

use std::{
    io, mem,
    os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd},
    ptr,
};

use tokio::{
    io::{AsyncWriteExt, Interest},
    net::UnixStream,
    time::{timeout_at, Instant},
};

// NUL is reserved before the ordinary UTF-8 line reader; it cannot start JSON.
const ATTEMPT_TAG: u8 = 0;
const ROLE_COUNT: usize = 4;
// Browser's FD3–6 order: requests, terminals, bootstrap, account proof.
const PIPE_ACCESS: [libc::c_int; ROLE_COUNT] = [
    libc::O_WRONLY,
    libc::O_RDONLY,
    libc::O_RDONLY,
    libc::O_WRONLY,
];
pub(crate) const ENTRY: &str = "--internal-massive-signup-attempt";
pub(crate) const HOLD: &str = "HOLD\n";

pub(crate) async fn is_massive(stream: &UnixStream) -> io::Result<bool> {
    stream
        .async_io(Interest::READABLE, || {
            let mut byte = 0_u8;
            // The buffer is one byte, and peeking leaves it for the chosen reader.
            let count = unsafe {
                libc::recv(
                    stream.as_raw_fd(),
                    ptr::from_mut(&mut byte).cast(),
                    1,
                    libc::MSG_PEEK | libc::MSG_DONTWAIT,
                )
            };
            if count < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(count == 1 && byte == ATTEMPT_TAG)
        })
        .await
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct PipeEnd {
    device: libc::dev_t,
    inode: libc::ino_t,
    access: libc::c_int,
}

impl PipeEnd {
    fn observe(fd: BorrowedFd<'_>) -> io::Result<Self> {
        let raw = fd.as_raw_fd();
        let mut metadata = mem::MaybeUninit::<libc::stat>::uninit();
        // fstat initializes metadata only on success. fd remains borrowed.
        if unsafe { libc::fstat(raw, metadata.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let metadata = unsafe { metadata.assume_init() };
        let flags = unsafe { libc::fcntl(raw, libc::F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if metadata.st_mode & libc::S_IFMT != libc::S_IFIFO || flags & libc::O_PATH != 0 {
            return Err(refused());
        }
        Ok(Self {
            device: metadata.st_dev,
            inode: metadata.st_ino,
            access: flags & libc::O_ACCMODE,
        })
    }

    fn same_pipe(self, other: Self) -> bool {
        self.device == other.device && self.inode == other.inode
    }
}

/// Only the trusted launch producer may issue this from retained endpoint
/// identities and an original deadline. Peer credentials are a comparison
/// operand, and do not independently attest the launch or browser owner.
struct LaunchExpectation {
    peer: Peer,
    pipes: [PipeEnd; ROLE_COUNT],
    deadline: Instant,
}

#[derive(Eq, PartialEq)]
struct Peer {
    pid: libc::pid_t,
    uid: libc::uid_t,
    gid: libc::gid_t,
}

impl Peer {
    fn observe(stream: &UnixStream) -> io::Result<Self> {
        let credentials = stream.peer_cred()?;
        let pid = credentials
            .pid()
            .filter(|pid| *pid > 0)
            .ok_or_else(refused)?;
        Ok(Self {
            pid,
            uid: credentials.uid(),
            gid: credentials.gid(),
        })
    }
}

fn refused() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "massive_handoff_refused")
}

// The fixed payload length fits c_uint and the macro's alignment arithmetic.
const CONTROL_BYTES: usize =
    unsafe { libc::CMSG_SPACE((ROLE_COUNT * mem::size_of::<RawFd>()) as libc::c_uint) as usize };
#[repr(C)]
struct Control {
    alignment: [libc::cmsghdr; 0],
    bytes: [u8; CONTROL_BYTES],
}

struct Received {
    tag: Option<u8>,
    rights: Vec<OwnedFd>,
}

fn read_message(stream: &UnixStream) -> io::Result<Received> {
    let mut control = Control {
        alignment: [],
        bytes: [0; CONTROL_BYTES],
    };
    let mut byte = 0_u8;
    let mut iov = libc::iovec {
        iov_base: ptr::from_mut(&mut byte).cast(),
        iov_len: 1,
    };

    // iov and the aligned control buffer remain live for the whole syscall
    // and the kernel-generated headers are inspected only within that buffer.
    let mut msg: libc::msghdr = unsafe { mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.bytes.as_mut_ptr().cast();
    msg.msg_controllen = CONTROL_BYTES;
    let count = unsafe {
        libc::recvmsg(
            stream.as_raw_fd(),
            &mut msg,
            libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC,
        )
    };
    if count < 0 {
        return Err(io::Error::last_os_error());
    }

    let mut rights = Vec::new();
    let mut groups = 0;
    let mut malformed = false;
    // Zero is the length of an empty ancillary payload.
    let header_len = unsafe { libc::CMSG_LEN(0) } as usize;
    let mut header = unsafe { libc::CMSG_FIRSTHDR(&msg) };
    while !header.is_null() {
        // CMSG_FIRSTHDR and CMSG_NXTHDR keep header reads inside msg_control.
        let entry = unsafe { &*header };
        let offset = header as usize - control.bytes.as_ptr() as usize;
        if entry.cmsg_len < header_len
            || msg
                .msg_controllen
                .checked_sub(offset)
                .is_none_or(|len| entry.cmsg_len > len)
        {
            return Err(refused());
        }
        if entry.cmsg_level == libc::SOL_SOCKET && entry.cmsg_type == libc::SCM_RIGHTS {
            groups += 1;
            let length = entry.cmsg_len - header_len;
            malformed |= length == 0 || !length.is_multiple_of(mem::size_of::<RawFd>());
            let raw = unsafe { libc::CMSG_DATA(header).cast::<RawFd>() };
            for index in 0..length / mem::size_of::<RawFd>() {
                // Each kernel-produced integer is a fresh descriptor in this
                // process. Take ownership before rejecting flags or the frame.
                rights.push(unsafe { OwnedFd::from_raw_fd(raw.add(index).read_unaligned()) });
            }
        } else {
            malformed = true;
        }
        header = unsafe { libc::CMSG_NXTHDR(&msg, header) };
    }
    if malformed || groups > 1 || msg.msg_flags & (libc::MSG_CTRUNC | libc::MSG_TRUNC) != 0 {
        return Err(refused());
    }
    Ok(Received {
        tag: (count == 1).then_some(byte),
        rights,
    })
}

async fn receive_attempt(
    stream: &UnixStream,
    expectation: Option<LaunchExpectation>,
) -> io::Result<[OwnedFd; ROLE_COUNT]> {
    use std::os::fd::AsFd;

    let expectation = expectation.ok_or_else(refused)?;
    let deadline = expectation.deadline;
    if Instant::now() >= deadline || Peer::observe(stream)? != expectation.peer {
        return Err(refused());
    }
    let received = timeout_at(deadline, async {
        let first = stream
            .async_io(Interest::READABLE, || read_message(stream))
            .await?;
        if first.tag != Some(ATTEMPT_TAG) {
            return Err(refused());
        }
        let handles: [OwnedFd; ROLE_COUNT] = first.rights.try_into().map_err(|_| refused())?;
        for (index, handle) in handles.iter().enumerate() {
            let observed = PipeEnd::observe(handle.as_fd())?;
            if observed.access != PIPE_ACCESS[index]
                || observed != expectation.pipes[index]
                || expectation.pipes[..index]
                    .iter()
                    .any(|prior| observed.same_pipe(*prior))
            {
                return Err(refused());
            }
        }
        // This is a one-way request. Require the sending half to close before
        // delivery; receive ancillary data here too so any extra rights close.
        let end = stream
            .async_io(Interest::READABLE, || read_message(stream))
            .await?;
        if end.tag.is_some() || !end.rights.is_empty() {
            return Err(refused());
        }
        Ok(handles)
    })
    .await
    .map_err(|_| refused())??;
    if Instant::now() >= deadline {
        return Err(refused());
    }
    Ok(received)
}

pub(crate) async fn refuse_unbound(mut stream: UnixStream) {
    // The installed route has no qualified launch producer in this slice.
    // Refuse before receiving any rights. Closing the stream releases the
    // kernel's unread copies. No ordinary command dispatch runs on this stream.
    drop(receive_attempt(&stream, None).await);
    let _ = stream.write_all(HOLD.as_bytes()).await;
}

#[cfg(test)]
mod tests;
