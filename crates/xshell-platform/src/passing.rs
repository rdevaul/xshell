//! Passing an open descriptor to the process at the other end of a Unix
//! socket (`SCM_RIGHTS`).
//!
//! The receiver gets its own descriptor for the same open object, with the
//! access the sender opened it with, whatever the receiver's own account
//! could open. That is what lets a process running as one account hand a
//! file it opened to a process running as another.

use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;

/// Room for one descriptor in a control message.
fn control_space() -> usize {
    // SAFETY: CMSG_SPACE only computes a size from its argument.
    unsafe { libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as libc::c_uint) as usize }
}

/// Write `bytes` to `stream`, all of them, with `descriptor` attached to
/// the first. `bytes` must not be empty: a descriptor travels with data.
pub fn send_with_descriptor(
    stream: &UnixStream,
    bytes: &[u8],
    descriptor: BorrowedFd<'_>,
) -> io::Result<()> {
    if bytes.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a descriptor must be sent with at least one byte",
        ));
    }
    let mut control = vec![0_u8; control_space()];
    let mut part = libc::iovec {
        iov_base: bytes.as_ptr() as *mut libc::c_void,
        iov_len: bytes.len(),
    };
    // SAFETY: `msghdr` is plain data; zeroed is its empty value.
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &mut part;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    message.msg_controllen = control.len() as _;
    // SAFETY: `message` points at `control`, which is CMSG_SPACE bytes, so
    // the first header and its data fit; the data is one `c_int`, written
    // unaligned because control buffers carry no alignment promise.
    unsafe {
        let header = libc::CMSG_FIRSTHDR(&message);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len =
            libc::CMSG_LEN(std::mem::size_of::<libc::c_int>() as libc::c_uint) as _;
        std::ptr::write_unaligned(
            libc::CMSG_DATA(header).cast::<libc::c_int>(),
            descriptor.as_raw_fd(),
        );
    }
    let sent = loop {
        // SAFETY: `message` and everything it points at (`part`, `bytes`,
        // `control`) outlive the call; sendmsg(2) only reads them.
        let sent = unsafe { libc::sendmsg(stream.as_raw_fd(), &message, 0) };
        if sent >= 0 {
            break sent as usize;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    };
    // The descriptor went with the first byte. Whatever did not fit in that
    // call follows as ordinary data.
    if sent < bytes.len() {
        use std::io::Write;
        let mut rest = stream;
        rest.write_all(&bytes[sent..])?;
    }
    Ok(())
}

/// Read into `buffer` from `stream`, once, and take a descriptor if one
/// came with those bytes. Returns how many bytes were read; zero means the
/// peer closed the connection.
pub fn receive_with_descriptor(
    stream: &UnixStream,
    buffer: &mut [u8],
) -> io::Result<(usize, Option<OwnedFd>)> {
    let mut control = vec![0_u8; control_space()];
    let mut part = libc::iovec {
        iov_base: buffer.as_mut_ptr().cast(),
        iov_len: buffer.len(),
    };
    // SAFETY: `msghdr` is plain data; zeroed is its empty value.
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &mut part;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    message.msg_controllen = control.len() as _;
    // Where the platform has it, the received descriptor is close-on-exec
    // from the moment it exists.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let flags = libc::MSG_CMSG_CLOEXEC;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let flags = 0;
    let read = loop {
        // SAFETY: `message` points at `part` (over `buffer`) and `control`,
        // all of which outlive the call and are writable.
        let read = unsafe { libc::recvmsg(stream.as_raw_fd(), &mut message, flags) };
        if read >= 0 {
            break read as usize;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    };
    let mut received = None;
    // SAFETY: the kernel filled `control` up to `msg_controllen`; the CMSG
    // macros walk only within that. Each descriptor in an SCM_RIGHTS
    // message is new and owned by this process, so wrapping it is sound,
    // and wrapping every one means none is leaked.
    unsafe {
        let mut header = libc::CMSG_FIRSTHDR(&message);
        while !header.is_null() {
            if (*header).cmsg_level == libc::SOL_SOCKET && (*header).cmsg_type == libc::SCM_RIGHTS {
                let data = libc::CMSG_DATA(header);
                let bytes = (*header).cmsg_len as usize - (data as usize - header as usize);
                for index in 0..bytes / std::mem::size_of::<libc::c_int>() {
                    let descriptor = OwnedFd::from_raw_fd(std::ptr::read_unaligned(
                        data.cast::<libc::c_int>().add(index),
                    ));
                    // Only the first is wanted; any other is closed here.
                    if received.is_none() {
                        received = Some(descriptor);
                    }
                }
            }
            header = libc::CMSG_NXTHDR(&message, header);
        }
    }
    if let Some(descriptor) = &received {
        crate::descriptors::set_cloexec(descriptor.as_raw_fd())?;
    }
    Ok((read, received))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Seek, Write};
    use std::os::fd::AsFd;

    #[test]
    fn a_descriptor_crosses_a_socket_with_its_bytes() {
        let (left, right) = UnixStream::pair().unwrap();
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(b"contents").unwrap();
        file.rewind().unwrap();
        send_with_descriptor(&left, b"header", file.as_fd()).unwrap();
        drop(file);

        let mut buffer = [0_u8; 64];
        let (read, descriptor) = receive_with_descriptor(&right, &mut buffer).unwrap();
        assert_eq!(&buffer[..read], b"header");
        let mut received = std::fs::File::from(descriptor.expect("a descriptor"));
        let mut contents = String::new();
        received.read_to_string(&mut contents).unwrap();
        assert_eq!(contents, "contents");
    }

    #[test]
    fn plain_bytes_arrive_without_a_descriptor_and_a_close_reads_as_zero() {
        let (mut left, right) = UnixStream::pair().unwrap();
        left.write_all(b"plain").unwrap();
        let mut buffer = [0_u8; 64];
        let (read, descriptor) = receive_with_descriptor(&right, &mut buffer).unwrap();
        assert_eq!(&buffer[..read], b"plain");
        assert!(descriptor.is_none());
        drop(left);
        let (read, descriptor) = receive_with_descriptor(&right, &mut buffer).unwrap();
        assert_eq!(read, 0);
        assert!(descriptor.is_none());
        // A descriptor needs a byte to travel with.
        let (left, _right) = UnixStream::pair().unwrap();
        let file = tempfile::tempfile().unwrap();
        assert!(send_with_descriptor(&left, b"", file.as_fd()).is_err());
    }
}
