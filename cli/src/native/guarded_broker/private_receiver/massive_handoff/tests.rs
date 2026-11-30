use super::*;

use std::{
    mem,
    net::Shutdown,
    os::fd::{AsFd, AsRawFd, FromRawFd, RawFd},
    ptr,
    time::Duration,
};

fn pipe() -> (OwnedFd, OwnedFd) {
    let mut ends = [-1; 2];
    // Wrong-role data and retained writers must fail assertions without waiting.
    assert_eq!(
        unsafe { libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) },
        0
    );
    // The successful syscall returned two fresh descriptors.
    unsafe { (OwnedFd::from_raw_fd(ends[0]), OwnedFd::from_raw_fd(ends[1])) }
}

#[test]
fn massive_handoff_fixture_pipe_reports_retained_writer_without_waiting() {
    use std::io::Read;

    let (reader, writer) = pipe();
    let flags = unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_GETFL) };
    // Check before reading so the regression test itself cannot hang.
    assert!(flags >= 0 && flags & libc::O_NONBLOCK != 0);
    let mut input = std::fs::File::from(reader);
    assert_eq!(
        input.read(&mut [0]).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    drop(writer);
    assert_eq!(input.read(&mut [0]).unwrap(), 0);
}

fn control_send(stream: &std::os::unix::net::UnixStream, fds: &[RawFd], tag: u8) {
    let mut control = [0_usize; 24];
    let mut tag = tag;
    let mut io = libc::iovec {
        iov_base: ptr::from_mut(&mut tag).cast(),
        iov_len: 1,
    };
    // All message pointers below refer to suitably aligned, live locals.
    unsafe {
        let mut msg: libc::msghdr = mem::zeroed();
        msg.msg_iov = &mut io;
        msg.msg_iovlen = 1;
        let size = mem::size_of_val(fds) as libc::c_uint;
        let space = libc::CMSG_SPACE(size) as usize;
        assert!(space <= mem::size_of_val(&control));
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = space;
        let hdr = libc::CMSG_FIRSTHDR(&msg);
        (*hdr).cmsg_len = libc::CMSG_LEN(size) as usize;
        (*hdr).cmsg_level = libc::SOL_SOCKET;
        (*hdr).cmsg_type = libc::SCM_RIGHTS;
        ptr::copy_nonoverlapping(fds.as_ptr(), libc::CMSG_DATA(hdr).cast(), fds.len());
        assert_eq!(
            libc::sendmsg(stream.as_raw_fd(), &msg, libc::MSG_NOSIGNAL),
            1
        );
    }
}

// Keep the opposite ends separately. Descriptor identities come from the
// selected fixture before the sender constructs its message.
fn roles() -> ([OwnedFd; ROLE_COUNT], [OwnedFd; ROLE_COUNT]) {
    let (request_read, request_write) = pipe();
    let (terminal_read, terminal_write) = pipe();
    let (bootstrap_read, bootstrap_write) = pipe();
    let (proof_read, proof_write) = pipe();
    (
        [request_write, terminal_read, bootstrap_read, proof_write],
        [request_read, terminal_write, bootstrap_write, proof_read],
    )
}

fn socket_pair() -> (std::os::unix::net::UnixStream, UnixStream) {
    let (sender, receiver) = std::os::unix::net::UnixStream::pair().unwrap();
    receiver.set_nonblocking(true).unwrap();
    (sender, UnixStream::from_std(receiver).unwrap())
}

fn expected(receiver: &UnixStream, ends: &[OwnedFd; ROLE_COUNT]) -> LaunchExpectation {
    LaunchExpectation {
        peer: Peer::observe(receiver).unwrap(),
        pipes: std::array::from_fn(|index| PipeEnd::observe(ends[index].as_fd()).unwrap()),
        deadline: Instant::now() + Duration::from_secs(2),
    }
}

#[tokio::test]
async fn massive_handoff_preserves_exact_four_descriptor_roles() {
    let (sender, receiver) = socket_pair();
    let (ends, [request_read, _, _, _]) = roles();
    let launch = expected(&receiver, &ends);
    control_send(
        &sender,
        &ends.each_ref().map(AsRawFd::as_raw_fd),
        ATTEMPT_TAG,
    );
    sender.shutdown(Shutdown::Write).unwrap();

    // Classification leaves the first byte and ancillary rights available.
    assert!(is_massive(&receiver).await.unwrap());
    let received = receive_attempt(&receiver, Some(launch))
        .await
        .expect("one exact handoff");
    assert!(received.iter().all(|fd| {
        let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) };
        flags >= 0 && flags & libc::FD_CLOEXEC != 0
    }));
    let mut output = std::fs::File::from(received.into_iter().next().unwrap());
    std::io::Write::write_all(&mut output, b"test").unwrap();
    let mut input = std::fs::File::from(request_read);
    let mut data = [0; 4];
    std::io::Read::read_exact(&mut input, &mut data).unwrap();
    assert_eq!(&data, b"test");
}

#[tokio::test]
async fn massive_handoff_leaves_ordinary_requests_in_the_stream() {
    use std::io::Write;
    use tokio::io::AsyncReadExt;
    let (mut sender, mut receiver) = socket_pair();
    let expected = b" \n{\"action\":\"status\"}\n";
    sender.write_all(expected).unwrap();
    assert!(!is_massive(&receiver).await.unwrap());
    let mut actual = [0; 22];
    receiver.read_exact(&mut actual).await.unwrap();
    assert_eq!(&actual, expected);
}

#[tokio::test]
async fn massive_handoff_unbound_route_refuses_before_receipt() {
    use std::io::Read;
    let (mut sender, receiver) = socket_pair();
    let (ends, [request_read, _, _, _]) = roles();
    control_send(
        &sender,
        &ends.each_ref().map(AsRawFd::as_raw_fd),
        ATTEMPT_TAG,
    );
    sender.shutdown(Shutdown::Write).unwrap();
    drop(ends);
    assert!(is_massive(&receiver).await.unwrap());

    refuse_unbound(receiver).await;
    let mut status = [0; 5];
    sender.read_exact(&mut status).unwrap();
    assert_eq!(&status, HOLD.as_bytes());
    let mut input = std::fs::File::from(request_read);
    assert_eq!(input.read(&mut [0]).unwrap(), 0);
}

#[tokio::test]
async fn massive_handoff_refuses_wrong_order_duplicate_or_missing_roles() {
    for order in [
        vec![0, 2, 1, 3],
        vec![0, 1, 2, 0],
        vec![0, 1, 2],
        vec![0, 1, 2, 3, 3],
    ] {
        let (sender, receiver) = socket_pair();
        let (ends, [request_read, _, _, _]) = roles();
        let mut input = std::fs::File::from(request_read);
        let launch = expected(&receiver, &ends);
        let descriptors = order
            .iter()
            .map(|&index| ends[index].as_raw_fd())
            .collect::<Vec<_>>();
        control_send(&sender, &descriptors, ATTEMPT_TAG);
        sender.shutdown(Shutdown::Write).unwrap();
        drop(ends);
        assert!(receive_attempt(&receiver, Some(launch)).await.is_err());
        // All locally installed rights for this pipe closed on the refusal.
        assert_eq!(std::io::Read::read(&mut input, &mut [0]).unwrap(), 0);
    }
}

#[tokio::test]
async fn massive_handoff_refuses_an_extra_frame_and_closes_its_rights() {
    use std::io::Read;
    let (sender, receiver) = socket_pair();
    let (ends, [request_read, _, _, _]) = roles();
    let (extra_read, extra_write) = pipe();
    let launch = expected(&receiver, &ends);
    control_send(
        &sender,
        &ends.each_ref().map(AsRawFd::as_raw_fd),
        ATTEMPT_TAG,
    );
    control_send(&sender, &[extra_write.as_raw_fd()], ATTEMPT_TAG);
    sender.shutdown(Shutdown::Write).unwrap();
    drop(ends);
    drop(extra_write);

    assert!(receive_attempt(&receiver, Some(launch)).await.is_err());
    for end in [request_read, extra_read] {
        assert_eq!(std::fs::File::from(end).read(&mut [0]).unwrap(), 0);
    }
}

#[tokio::test]
async fn massive_handoff_refuses_offline_expiry_foreign_peer_and_missing_eof() {
    let (sender, receiver) = socket_pair();
    let (ends, [request_read, _, _, _]) = roles();
    let mut wrong = expected(&receiver, &ends);
    wrong.peer.pid += 1;
    assert!(receive_attempt(&receiver, Some(wrong)).await.is_err());
    let mut expired = expected(&receiver, &ends);
    expired.deadline = Instant::now();
    assert!(receive_attempt(&receiver, Some(expired)).await.is_err());

    let mut live = expected(&receiver, &ends);
    live.deadline = Instant::now() + Duration::from_millis(50);
    control_send(
        &sender,
        &ends.each_ref().map(AsRawFd::as_raw_fd),
        ATTEMPT_TAG,
    );
    drop(ends);
    assert!(receive_attempt(&receiver, Some(live)).await.is_err());
    assert_eq!(
        std::io::Read::read(&mut std::fs::File::from(request_read), &mut [0]).unwrap(),
        0
    );
}
