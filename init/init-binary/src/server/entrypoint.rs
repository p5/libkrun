// SPDX-License-Identifier: Apache-2.0

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::process;
use std::ptr;
use std::sync::{Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use krun_init_common::control::{self, Request, Response};
use nix::sys::socket::{setsockopt, sockopt::SendTimeout};
use nix::sys::time::TimeVal;
use nix::unistd::{self, ForkResult, Pid};

use super::{
    FdIo, Server, exit_status, failure, guest_to_host, hello, invalid, last_error, peer_is_host,
    pidfd_open, pidfd_send_signal, pipe, pollfd, set_nonblocking,
};

const ACK_TIMEOUT: Duration = Duration::from_secs(5);

struct Handshake<'a> {
    socket: BorrowedFd<'a>,
    deadline: Instant,
}

impl Handshake<'_> {
    fn request_start(&mut self) -> io::Result<bool> {
        if !hello(self)? {
            return Ok(false);
        }
        if matches!(control::read::<Request>(self)?, Request::StartEntrypoint) {
            return Ok(true);
        }
        let error = failure(libc::EPERM, "only the configured entrypoint may be started");
        control::write(self, &Response::Failed(error))?;
        Ok(false)
    }

    fn wait(&self) -> io::Result<()> {
        loop {
            let remaining = self.deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let ms = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
            let mut fd = pollfd(self.socket, libc::POLLIN);
            match unsafe { libc::poll(&mut fd, 1, ms) } {
                1 => return Ok(()),
                -1 if last_error().kind() != io::ErrorKind::Interrupted => return Err(last_error()),
                _ => {}
            }
        }
    }
}

impl Read for Handshake<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.wait()?;
        FdIo(self.socket).read(buf)
    }
}

impl Write for Handshake<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        FdIo(self.socket).write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn requested(socket: &OwnedFd, deadline: Instant) -> io::Result<bool> {
    let mut io = Handshake {
        socket: socket.as_fd(),
        deadline,
    };
    io.request_start().or_else(|e| match e.kind() {
        io::ErrorKind::UnexpectedEof
        | io::ErrorKind::InvalidData
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::BrokenPipe => Ok(false),
        _ => Err(e),
    })
}

impl Server {
    pub fn supervise(self, timeout_ms: u32, run: impl FnOnce() -> i32) -> io::Result<i32> {
        let listener = self.listener;
        set_nonblocking(listener.as_fd())?;
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.into());
        let pending = Handshake {
            socket: listener.as_fd(),
            deadline,
        };
        loop {
            pending.wait()?;
            let fd = unsafe {
                libc::accept4(
                    listener.as_raw_fd(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    libc::SOCK_CLOEXEC,
                )
            };
            if fd < 0 {
                let e = last_error();
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::Interrupted
                        | io::ErrorKind::ConnectionAborted
                ) {
                    continue;
                }
                return Err(e);
            }
            let socket = unsafe { OwnedFd::from_raw_fd(fd) };
            if !peer_is_host(&socket) {
                continue;
            }
            setsockopt(&socket, SendTimeout, &TimeVal::new(5, 0))?;
            if requested(&socket, deadline)? {
                return launch(socket, run);
            }
        }
    }
}

fn launch(socket: OwnedFd, run: impl FnOnce() -> i32) -> io::Result<i32> {
    let (stdout, out) = pipe()?;
    let (stderr, err) = pipe()?;
    let (status, done) = pipe()?;
    let null = File::open("/dev/null")?;
    let pid = match unsafe { unistd::fork()? } {
        ForkResult::Child => {
            if unistd::dup2_stdin(null).is_err()
                || unistd::dup2_stdout(out).is_err()
                || unistd::dup2_stderr(err).is_err()
            {
                // Returning to PID 1's error handler would shut down the guest.
                unsafe { libc::_exit(125) }
            }
            process::exit(run())
        }
        ForkResult::Parent { child } => child,
    };
    drop((null, out, err));
    let pidfd = pidfd_open(pid.as_raw()).inspect_err(|_| {
        // An unreaped child still owns its PID even when pidfd_open fails.
        unsafe { libc::kill(pid.as_raw(), libc::SIGKILL) };
        let _ = reap(pid);
    })?;
    let mut io = FdIo(socket.as_fd());
    if let Err(e) = control::write(&mut io, &Response::Started { pid: pid.as_raw() }) {
        let _ = pidfd_send_signal(pidfd.as_fd(), libc::SIGKILL);
        reap(pid)?;
        return Err(e);
    }

    let (tx, rx) = mpsc::channel();
    thread::scope(|scope| {
        scope.spawn(|| {
            let result = signals(&socket, &pidfd);
            if result.is_err() {
                let _ = pidfd_send_signal(pidfd.as_fd(), libc::SIGKILL);
            }
            let _ = tx.send(result);
        });
        let waiter = scope.spawn(move || {
            let raw = reap(pid)?;
            FdIo(done.as_fd()).write_all(&raw.to_ne_bytes())?;
            Ok::<_, io::Error>(exit_status(raw).shell_code())
        });
        let result = guest_to_host(&socket, &stdout, Some(&stderr), &status, &Mutex::new(()))
            .and_then(|_| rx.recv_timeout(ACK_TIMEOUT).map_err(io::Error::other)?);
        if result.is_err() {
            let _ = pidfd_send_signal(pidfd.as_fd(), libc::SIGKILL);
        }
        unsafe { libc::shutdown(socket.as_raw_fd(), libc::SHUT_RDWR) };
        result?;
        waiter.join().unwrap()
    })
}

fn signals(socket: &OwnedFd, pidfd: &OwnedFd) -> io::Result<()> {
    let mut io = FdIo(socket.as_fd());
    loop {
        match control::read::<Request>(&mut io)? {
            Request::Signal { signal } => {
                let _ = pidfd_send_signal(pidfd.as_fd(), signal);
            }
            Request::ExitAck => {
                // An early acknowledgement must not disable disconnect handling.
                let mut fd = pollfd(pidfd.as_fd(), libc::POLLIN);
                if unsafe { libc::poll(&mut fd, 1, 0) } != 1 {
                    return Err(invalid("exit acknowledgement before workload exit"));
                }
                return Ok(());
            }
            _ => return Err(invalid("unexpected entrypoint request")),
        }
    }
}

fn reap(child: Pid) -> io::Result<i32> {
    // PID 1 also inherits orphaned grandchildren.
    let target = if unistd::getpid().as_raw() == 1 {
        -1
    } else {
        child.as_raw()
    };
    loop {
        let mut status = 0;
        let pid = unsafe { libc::waitpid(target, &mut status, 0) };
        if pid == child.as_raw() {
            return Ok(status);
        }
        if pid < 0 && last_error().kind() != io::ErrorKind::Interrupted {
            return Err(last_error());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use krun_init_common::client::{ClientError, Connection, SessionIo};
    use krun_init_common::control::{ExecSpec, ExitStatus};
    use std::os::unix::net::UnixStream;

    fn endpoint() -> (UnixStream, OwnedFd) {
        let (host, guest) = UnixStream::pair().unwrap();
        (host, guest.into())
    }

    #[test]
    fn failed_handshakes_leave_the_entrypoint_available() {
        let (mut host, guest) = endpoint();
        control::write(&mut host, &Request::StartEntrypoint).unwrap();
        assert!(!requested(&guest, Instant::now() + ACK_TIMEOUT).unwrap());

        for send_hello in [false, true] {
            let (host, guest) = endpoint();
            let worker = thread::spawn(move || requested(&guest, Instant::now() + ACK_TIMEOUT));
            if send_hello {
                drop(Connection::from_stream(host).unwrap());
            } else {
                drop(host);
            }
            assert!(!worker.join().unwrap().unwrap());
        }
    }

    #[test]
    fn only_the_configured_workload_can_start() {
        let (host, guest) = endpoint();
        let worker =
            thread::spawn(move || requested(&guest, Instant::now() + ACK_TIMEOUT).unwrap());
        let conn = Connection::from_stream(host).unwrap();
        let err = conn.exec(&ExecSpec::default()).unwrap_err();
        assert!(matches!(err,ClientError::SpawnFailed(f) if f.errno==libc::EPERM));
        assert!(!worker.join().unwrap());

        let (mut host, guest) = endpoint();
        host.write_all(&[0]).unwrap();
        assert_eq!(
            requested(&guest, Instant::now() + Duration::from_millis(50))
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
    }

    #[test]
    fn relays_the_entrypoint_and_acknowledges_its_exit() {
        let (host, guest) = endpoint();
        let worker = thread::spawn(move || {
            assert!(requested(&guest, Instant::now() + ACK_TIMEOUT).unwrap());
            launch(guest, || unsafe {
                libc::execl(
                    c"/bin/sh".as_ptr(),
                    c"sh".as_ptr(),
                    c"-c".as_ptr(),
                    c"printf first; printf second >&2; exit 37".as_ptr(),
                    ptr::null::<libc::c_char>(),
                );
                libc::_exit(127)
            })
            .unwrap()
        });
        let session = Connection::from_stream(host)
            .unwrap()
            .start_entrypoint()
            .unwrap();
        let (out, stdout) = pipe().unwrap();
        let (err, stderr) = pipe().unwrap();
        let (stdin, writer) = pipe().unwrap();
        File::from(writer).write_all(b"ignored").unwrap();
        let status = session
            .run(
                SessionIo::Pipes {
                    stdin: Some(stdin),
                    stdout,
                    stderr,
                },
                None,
            )
            .unwrap();
        assert_eq!(status, ExitStatus::Exited(37));
        assert_eq!(worker.join().unwrap(), 37);
        assert_eq!(io::read_to_string(File::from(out)).unwrap(), "first");
        assert_eq!(io::read_to_string(File::from(err)).unwrap(), "second");
    }

    #[test]
    fn acknowledgement_cannot_detach_a_running_workload() {
        let (mut host, guest) = endpoint();
        let pidfd = pidfd_open(unistd::getpid().as_raw()).unwrap();
        control::write(&mut host, &Request::ExitAck).unwrap();
        assert_eq!(
            signals(&guest, &pidfd).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn losing_the_controller_reaps_the_workload() {
        let (host, guest) = endpoint();
        let worker = thread::spawn(move || {
            assert!(requested(&guest, Instant::now() + ACK_TIMEOUT).unwrap());
            launch(guest, || unsafe {
                libc::execl(
                    c"/bin/sleep".as_ptr(),
                    c"sleep".as_ptr(),
                    c"10".as_ptr(),
                    ptr::null::<libc::c_char>(),
                );
                libc::_exit(1)
            })
        });
        let session = Connection::from_stream(host)
            .unwrap()
            .start_entrypoint()
            .unwrap();
        let pid = session.pid();
        drop(session);
        assert!(worker.join().unwrap().is_err());
        assert_eq!(
            pidfd_open(pid).unwrap_err().raw_os_error(),
            Some(libc::ESRCH)
        );
    }
}
