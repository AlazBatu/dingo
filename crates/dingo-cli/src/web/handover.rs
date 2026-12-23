//! Replaces the `dingo web` process without letting go of its port.
//!
//! An open tab sends the access key to whoever answers on the port. If a restart
//! freed the port even for a moment, another account could take it, read the key
//! and use it on the restarted server. So the listening socket stays open across
//! `exec`, and connections made meanwhile wait in its queue. Without `exec` this
//! is not possible, so `WebHost::can_restart` refuses Reload on Windows.

use std::io;
use std::net::TcpListener;
use std::process::Command;

#[cfg(unix)]
pub(super) use unix::{inherited_listener, replace_process};

#[cfg(not(unix))]
pub(super) fn inherited_listener(_port: u16) -> Option<TcpListener> {
    None
}

#[cfg(not(unix))]
pub(super) fn replace_process(_: Command, _: &str, _: &TcpListener) -> io::Error {
    io::ErrorKind::Unsupported.into()
}

#[cfg(unix)]
mod unix {
    use std::io::Write;
    use std::net::{Ipv4Addr, SocketAddr};
    use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;

    use super::{io, Command, TcpListener};

    /// Carries the descriptor number of the listening socket across `exec`.
    const LISTENER_ENV: &str = "DINGO_WEB_LISTENER_FD";

    /// Replaces this process with `command`, which gets `input` on stdin and
    /// keeps `listener` open. Returns only on failure, and this process then
    /// goes on owning the listener.
    pub(in crate::web) fn replace_process(
        command: Command,
        input: &str,
        listener: &TcpListener,
    ) -> io::Error {
        let fd = listener.as_raw_fd();
        // `leave_open_for_exec` can detach the calling thread from the descriptors
        // of the others, so it gets a thread that ends when `exec` fails.
        std::thread::scope(|scope| {
            let attempt = scope.spawn(move || {
                leave_open_for_exec(fd);
                let err = exec(command, input, fd);
                undo_exec(fd);
                err
            });
            attempt
                .join()
                .unwrap_or_else(|_| io::Error::other("the restart thread panicked"))
        })
    }

    fn exec(mut command: Command, input: &str, fd: RawFd) -> io::Error {
        match filled_pipe(input) {
            Ok(stdin) => command
                .env(LISTENER_ENV, fd.to_string())
                .stdin(stdin)
                .exec(),
            Err(err) => err,
        }
    }

    fn filled_pipe(input: &str) -> io::Result<OwnedFd> {
        let (mut sender, receiver) = UnixStream::pair()?;
        sender.write_all(input.as_bytes())?;
        Ok(receiver.into())
    }

    /// Lets `fd` survive `exec` in this thread, but not in a child process.
    ///
    /// Other threads start worker CLIs at any time, and `exec` takes long enough
    /// for one to inherit a socket that is merely not close-on-exec. The worker
    /// would then hold the port for as long as it lives. Sending the socket as a
    /// message avoids that too, but macOS can break a socket in such a message.
    fn leave_open_for_exec(fd: RawFd) {
        #[cfg(target_vendor = "apple")]
        {
            // From <sys/fcntl.h>; the `libc` crate does not have it.
            const FD_CLOFORK: libc::c_int = 2;
            set_descriptor_flags(fd, FD_CLOFORK);
        }
        #[cfg(not(target_vendor = "apple"))]
        {
            #[cfg(target_os = "linux")]
            unshare_descriptors();
            set_descriptor_flags(fd, 0);
        }
    }

    /// Gives this thread its own copy of the descriptor table. Containers often
    /// forbid the first call, and kernels before 5.9 lack the second.
    #[cfg(target_os = "linux")]
    fn unshare_descriptors() {
        // SAFETY: neither call takes a pointer. The range holds no descriptor, so
        // the second call closes nothing.
        unsafe {
            if libc::unshare(libc::CLONE_FILES) == -1 {
                let none = libc::c_uint::MAX;
                libc::syscall(libc::SYS_close_range, none, none, libc::CLOSE_RANGE_UNSHARE);
            }
        }
    }

    /// A failed attempt leaves its changes behind in this process.
    fn undo_exec(fd: RawFd) {
        set_descriptor_flags(fd, libc::FD_CLOEXEC);
        if let Ok(null) = std::fs::File::open("/dev/null") {
            // SAFETY: replaces stdin, which now holds the key.
            unsafe { libc::dup2(null.as_raw_fd(), libc::STDIN_FILENO) };
        }
        // SAFETY: restores the disposition that every Rust program starts with. A
        // closed pipe would otherwise end this server.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
    }

    fn set_descriptor_flags(fd: RawFd, flags: libc::c_int) -> bool {
        // SAFETY: changes the flags of a descriptor and touches no memory.
        unsafe { libc::fcntl(fd, libc::F_SETFD, flags) != -1 }
    }

    /// Takes over the listener that [`replace_process`] left open for `port`.
    /// Call it before starting any thread or child process, so that no child
    /// inherits the socket or the variable.
    pub(in crate::web) fn inherited_listener(port: u16) -> Option<TcpListener> {
        let number = std::env::var_os(LISTENER_ENV)?;
        std::env::remove_var(LISTENER_ENV);
        adopt(number.to_str()?.parse().ok()?, port)
    }

    /// Accepts `fd` only when it is a socket that listens on `127.0.0.1:port`.
    fn adopt(fd: RawFd, port: u16) -> Option<TcpListener> {
        if !is_listening(fd) {
            return None;
        }
        // SAFETY: `fd` is an open socket, and no other object in this process owns
        // it. The branch below gives it up again without closing it.
        let listener = unsafe { TcpListener::from_raw_fd(fd) };
        let expected = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let matches = listener.local_addr().is_ok_and(|addr| addr == expected);
        if !matches || !set_descriptor_flags(fd, libc::FD_CLOEXEC) {
            let _ = listener.into_raw_fd();
            return None;
        }
        Some(listener)
    }

    /// Only asks. Calling `listen` again would answer it as well, but on macOS
    /// that resets connections that arrive around the same time.
    #[cfg(target_vendor = "apple")]
    fn is_listening(fd: RawFd) -> bool {
        const TCPS_LISTEN: u8 = 1;
        // SAFETY: zero is a valid value for this struct of numbers.
        let mut info: libc::tcp_connection_info = unsafe { std::mem::zeroed() };
        let (level, name) = (libc::IPPROTO_TCP, libc::TCP_CONNECTION_INFO);
        socket_option(fd, level, name, &mut info) && info.tcpi_state == TCPS_LISTEN
    }

    #[cfg(not(target_vendor = "apple"))]
    fn is_listening(fd: RawFd) -> bool {
        let mut listening: libc::c_int = 0;
        let (level, name) = (libc::SOL_SOCKET, libc::SO_ACCEPTCONN);
        socket_option(fd, level, name, &mut listening) && listening != 0
    }

    /// Fills `value`, whose C type must be the one that the option has. Fails for
    /// an `fd` that is closed or not a socket.
    fn socket_option<T: Copy>(
        fd: RawFd,
        level: libc::c_int,
        name: libc::c_int,
        value: &mut T,
    ) -> bool {
        let mut size = std::mem::size_of::<T>() as libc::socklen_t;
        let target = std::ptr::from_mut(value).cast();
        // SAFETY: the kernel writes at most `size` bytes to `value`.
        unsafe { libc::getsockopt(fd, level, name, target, &mut size) == 0 }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::net::{TcpStream, UdpSocket};
        use std::os::unix::net::UnixListener;

        #[test]
        fn a_child_started_during_the_restart_does_not_inherit_the_listener() {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let fd = listener.as_raw_fd();
            let child_has_it = || {
                let mut probe = Command::new("ls");
                probe
                    .arg(format!("/dev/fd/{fd}"))
                    .output()
                    .unwrap()
                    .status
                    .success()
            };
            std::thread::scope(|scope| {
                let (ready, wait_until_ready) = std::sync::mpsc::channel();
                let (finish, wait_to_finish) = std::sync::mpsc::channel::<()>();
                scope.spawn(move || {
                    leave_open_for_exec(fd);
                    ready.send(()).unwrap();
                    let _ = wait_to_finish.recv();
                });
                wait_until_ready.recv().unwrap();
                assert!(!child_has_it());
                drop(finish);
            });

            // The probe does notice a descriptor that children inherit.
            assert!(set_descriptor_flags(fd, 0));
            assert!(child_has_it());
        }

        #[test]
        fn only_a_loopback_listener_on_the_expected_port_is_adopted() {
            let port_of = |addr: io::Result<SocketAddr>| addr.unwrap().port();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = port_of(listener.local_addr());
            assert!(adopt(-1, port).is_none());
            assert!(adopt(listener.as_raw_fd(), port ^ 1).is_none());

            let client = TcpStream::connect(("127.0.0.1", port)).unwrap();
            assert!(adopt(client.as_raw_fd(), port_of(client.local_addr())).is_none());
            let every_interface = TcpListener::bind("0.0.0.0:0").unwrap();
            let its_port = port_of(every_interface.local_addr());
            assert!(adopt(every_interface.as_raw_fd(), its_port).is_none());
            let datagram = UdpSocket::bind("127.0.0.1:0").unwrap();
            assert!(adopt(datagram.as_raw_fd(), port_of(datagram.local_addr())).is_none());
            let path = std::env::temp_dir().join(format!("dg-adopt-{}", std::process::id()));
            let _ = std::fs::remove_file(&path);
            let local = UnixListener::bind(&path).unwrap();
            std::fs::remove_file(&path).unwrap();
            assert!(adopt(local.as_raw_fd(), port).is_none());

            // The refusals above left the socket open and in place.
            let adopted = adopt(listener.into_raw_fd(), port).expect("our own listener");
            assert!(adopted.accept().is_ok());
        }
    }
}
