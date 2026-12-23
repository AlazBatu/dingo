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

    const UNPROTECTED: &str = "Dingo web UI: this system cannot hide the port from programs that \
         start during Reload. If the port stays in use after Dingo stops, end those programs.";

    /// Replaces this process with `command`, which gets `input` on stdin and
    /// keeps `listener` open. Returns only on failure, and this process then
    /// goes on owning the listener.
    pub(in crate::web) fn replace_process(
        command: Command,
        input: &str,
        listener: &TcpListener,
    ) -> io::Error {
        replace_process_after(leave_open_for_exec, command, input, listener)
    }

    /// `leave_open` makes the listener survive `exec` and returns whether child
    /// processes still cannot inherit it.
    fn replace_process_after(
        leave_open: fn(RawFd) -> bool,
        command: Command,
        input: &str,
        listener: &TcpListener,
    ) -> io::Error {
        let fd = listener.as_raw_fd();
        // `leave_open_for_exec` can detach the calling thread from the descriptors
        // of the others, so it gets a thread that ends when `exec` fails.
        std::thread::scope(|scope| {
            let attempt = std::thread::Builder::new().spawn_scoped(scope, move || {
                if !leave_open(fd) {
                    // Not `eprintln`, which panics when nobody reads the log.
                    let _ = writeln!(io::stderr(), "{UNPROTECTED}");
                }
                let err = exec(command, input, fd);
                undo_exec(fd);
                err
            });
            match attempt {
                Ok(attempt) => attempt
                    .join()
                    .unwrap_or_else(|_| io::Error::other("the restart thread panicked")),
                Err(err) => err,
            }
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

    /// Lets `fd` survive `exec` in this thread. Returns whether a child process
    /// still cannot inherit it.
    ///
    /// Other threads start worker CLIs at any time, and `exec` takes long enough
    /// for one to inherit a socket that is merely not close-on-exec. The worker
    /// would then hold the port for as long as it lives. Sending the socket as a
    /// message avoids that too, but macOS can break a socket in such a message.
    ///
    /// Reload goes ahead even without this protection. Only a child started in the
    /// milliseconds before `exec` gets the socket, and it runs as the same user.
    /// The access key only keeps other users out.
    #[cfg(target_vendor = "apple")]
    fn leave_open_for_exec(fd: RawFd) -> bool {
        // From <sys/fcntl.h>; the `libc` crate does not have it.
        const FD_CLOFORK: libc::c_int = 2;
        set_descriptor_flags(fd, FD_CLOFORK);
        // macOS 26 and older ignore the flag and still report success.
        // SAFETY: reads the flags of a descriptor and touches no memory.
        unsafe { libc::fcntl(fd, libc::F_GETFD) == FD_CLOFORK }
    }

    #[cfg(not(target_vendor = "apple"))]
    fn leave_open_for_exec(fd: RawFd) -> bool {
        let private = unshare_descriptors();
        set_descriptor_flags(fd, 0);
        private
    }

    /// Gives this thread its own copy of the descriptor table, or returns false.
    /// Containers often forbid the first call, and kernels before 5.9 lack the
    /// second.
    #[cfg(target_os = "linux")]
    fn unshare_descriptors() -> bool {
        // SAFETY: neither call takes a pointer. The range holds no descriptor, so
        // the second call closes nothing.
        unsafe {
            let none = libc::c_uint::MAX;
            libc::unshare(libc::CLONE_FILES) == 0
                || libc::syscall(libc::SYS_close_range, none, none, libc::CLOSE_RANGE_UNSHARE) == 0
        }
    }

    #[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
    fn unshare_descriptors() -> bool {
        false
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

        /// Starts `ls`, which reports whether it inherited `fd`.
        fn child_inherits(fd: RawFd) -> bool {
            let mut probe = Command::new("ls");
            let output = probe.arg(format!("/dev/fd/{fd}")).output().unwrap();
            output.status.success()
        }

        /// On Linux only a system call filter can forbid both calls. macOS 27 is
        /// Darwin 27.
        fn system_can_hide_descriptors() -> bool {
            if cfg!(target_os = "linux") {
                let status = std::fs::read_to_string("/proc/self/status").unwrap();
                return status.contains("Seccomp:\t0");
            }
            // SAFETY: zero is a valid value, and `uname` ends each text with a zero.
            let release = unsafe {
                let mut system: libc::utsname = std::mem::zeroed();
                assert_eq!(libc::uname(&mut system), 0);
                std::ffi::CStr::from_ptr(system.release.as_ptr()).to_owned()
            };
            let release = release.to_str().unwrap();
            let major: u32 = release.split('.').next().unwrap().parse().unwrap();
            cfg!(target_vendor = "apple") && major >= 27
        }

        #[test]
        fn a_child_started_during_the_restart_does_not_inherit_the_listener() {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let fd = listener.as_raw_fd();
            std::thread::scope(|scope| {
                let (ready, wait_until_ready) = std::sync::mpsc::channel();
                let (finish, wait_to_finish) = std::sync::mpsc::channel::<()>();
                scope.spawn(move || {
                    ready.send(leave_open_for_exec(fd)).unwrap();
                    let _ = wait_to_finish.recv();
                });
                let hidden = wait_until_ready.recv().unwrap();
                assert_eq!(child_inherits(fd), !hidden, "the answer is wrong");
                assert!(hidden || !system_can_hide_descriptors());
                // Not `eprintln`, which the test runner hides.
                let case = if hidden { "hidden from" } else { "open to" };
                let mut log = io::stderr();
                writeln!(log, "during Reload the port is {case} children").unwrap();
                drop(finish);
            });

            // The probe does notice a descriptor that children inherit.
            assert!(set_descriptor_flags(fd, 0));
            assert!(child_inherits(fd));
        }

        const STAGE: &str = "DINGO_TEST_HANDOVER_STAGE";

        /// Runs one test of this binary again, on the main thread of a process of
        /// its own.
        fn this_test(name: &str, stage: &str) -> Command {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", "--nocapture", "--test-threads=1"])
                .arg(format!("web::handover::unix::tests::{name}"))
                .env(STAGE, stage);
            command
        }

        #[test]
        fn a_restart_that_cannot_hide_the_listener_still_hands_it_over() {
            const NAME: &str = "a_restart_that_cannot_hide_the_listener_still_hands_it_over";
            match std::env::var(STAGE).ok().as_deref() {
                None => {
                    let output = this_test(NAME, "old").output().unwrap();
                    let log = String::from_utf8_lossy(&output.stderr);
                    let report = String::from_utf8_lossy(&output.stdout);
                    assert!(output.status.success(), "{report}{log}");
                    assert!(report.contains("handed over"), "{report}{log}");
                    assert_eq!(log.matches(UNPROTECTED).count(), 1, "{log}");
                }
                Some("old") => {
                    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                    let port = listener.local_addr().unwrap().port();
                    let unprotected = |fd| {
                        assert!(set_descriptor_flags(fd, 0));
                        false
                    };
                    let next = this_test(NAME, &port.to_string());
                    let err = replace_process_after(unprotected, next, "", &listener);
                    panic!("not replaced: {err}");
                }
                Some(port) => {
                    let port = port.parse().unwrap();
                    let listener = inherited_listener(port).expect("the listener was lost");
                    let _client = TcpStream::connect(("127.0.0.1", port)).unwrap();
                    listener.accept().unwrap();
                    println!("handed over");
                }
            }
        }

        #[test]
        fn a_restart_without_a_free_thread_keeps_the_old_server() {
            const NAME: &str = "a_restart_without_a_free_thread_keeps_the_old_server";
            if std::env::var_os(STAGE).is_none() {
                // No system can start a thread with a stack this large.
                let output = this_test(NAME, "limited")
                    .env("RUST_MIN_STACK", (1_u64 << 60).to_string())
                    .output()
                    .unwrap();
                let report = String::from_utf8_lossy(&output.stdout);
                let log = String::from_utf8_lossy(&output.stderr);
                assert!(output.status.success(), "{report}{log}");
                assert!(report.contains("still serving"), "{report}{log}");
                return;
            }
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let next = Command::new("/usr/bin/true");
            let err = replace_process(next, "", &listener);
            let _client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            listener.accept().unwrap();
            assert!(!child_inherits(listener.as_raw_fd()));
            println!("still serving after: {err}");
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
