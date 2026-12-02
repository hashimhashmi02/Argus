//! Who is on the other end of a local connection.
//!
//! A client reaches the engine by name, and a name can be taken. The pipe -- or
//! on Unix the socket -- belongs to whoever creates it first, so another user on
//! the same machine who creates `argus-<you>` before your engine starts would
//! receive everything your CLI and window send: what you type into agents, your
//! approvals, your spawns. The engine itself would just fail to start, which
//! looks like a bug rather than an attack.
//!
//! So the client asks the operating system who is serving the connection, and
//! talks only to a server running as the same user it is. Not "a process
//! called argus-engine" -- a name is exactly what an impostor controls -- but
//! the account, which it does not.

use std::io;

/// Why a server was not trusted.
#[derive(Debug)]
pub(crate) enum Refusal {
    /// It runs as another user, named as the operating system names them.
    Foreign(String),
    /// Who it runs as could not be established. Not trusted either: a check
    /// that passes when it cannot run is not a check.
    Unverified(io::Error),
}

#[cfg(windows)]
pub(crate) use windows::verify_pipe_server;

#[cfg(unix)]
pub(crate) use unix::verify_socket_server;

#[cfg(windows)]
mod windows {
    use std::io;
    use std::os::windows::io::AsRawHandle;

    use tokio::net::windows::named_pipe::NamedPipeClient;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{
        EqualSid, GetTokenInformation, PSID, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    use super::Refusal;

    /// Check that the process serving `pipe` runs as the same user as this one.
    pub(crate) fn verify_pipe_server(pipe: &NamedPipeClient) -> Result<(), Refusal> {
        let me =
            UserSid::of_process(unsafe { GetCurrentProcess() }).map_err(Refusal::Unverified)?;
        verify_against(pipe.as_raw_handle() as HANDLE, me.sid())
    }

    /// The comparison itself, against any expected user, so a test can play
    /// the part of a stranger without a second account on the machine.
    pub(super) fn verify_against(pipe: HANDLE, expected: PSID) -> Result<(), Refusal> {
        let mut pid = 0u32;
        // SAFETY: `pipe` is a live client handle and `pid` a valid out-pointer.
        if unsafe { GetNamedPipeServerProcessId(pipe, &mut pid) } == 0 {
            return Err(Refusal::Unverified(io::Error::last_os_error()));
        }
        // Query-only access, which Windows grants for most processes a user
        // can see. An engine started elevated by a client that is not is the
        // one case it may refuse -- and then this fails closed, by design.
        // SAFETY: plain call; a null result is handled.
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return Err(Refusal::Unverified(io::Error::last_os_error()));
        }
        let process = Owned(process);
        let server = UserSid::of_process(process.0).map_err(Refusal::Unverified)?;

        // SAFETY: both SIDs are valid for the duration of the call.
        if unsafe { EqualSid(server.sid(), expected) } != 0 {
            Ok(())
        } else {
            Err(Refusal::Foreign(sid_string(server.sid())))
        }
    }

    /// A handle, closed when dropped.
    struct Owned(HANDLE);

    impl Drop for Owned {
        fn drop(&mut self) {
            // SAFETY: the handle was opened by this module and is closed once.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// A process's user, as the `TOKEN_USER` Windows hands back, kept in the
    /// buffer the SID it points to lives in.
    struct UserSid {
        /// `u64`s rather than bytes, so the `TOKEN_USER` at its start is
        /// properly aligned.
        buf: Vec<u64>,
    }

    impl UserSid {
        fn of_process(process: HANDLE) -> io::Result<Self> {
            let mut token: HANDLE = std::ptr::null_mut();
            // SAFETY: `process` is a valid handle, `token` a valid out-pointer.
            if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let token = Owned(token);

            // Asked once for the size, once for the data.
            let mut len = 0u32;
            // SAFETY: a null buffer of length zero is the documented size query.
            unsafe { GetTokenInformation(token.0, TokenUser, std::ptr::null_mut(), 0, &mut len) };
            if len == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut buf = vec![0u64; (len as usize).div_ceil(8)];
            // SAFETY: `buf` holds at least `len` bytes.
            if unsafe {
                GetTokenInformation(token.0, TokenUser, buf.as_mut_ptr().cast(), len, &mut len)
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { buf })
        }

        fn sid(&self) -> PSID {
            // SAFETY: `buf` starts with the `TOKEN_USER` Windows wrote into it.
            unsafe { (*self.buf.as_ptr().cast::<TOKEN_USER>()).User.Sid }
        }
    }

    /// `S-1-5-21-...`, for saying who a stranger is.
    fn sid_string(sid: PSID) -> String {
        let mut wide: *mut u16 = std::ptr::null_mut();
        // SAFETY: `sid` is valid; on success `wide` is a string Windows
        // allocated, freed below.
        if unsafe { ConvertSidToStringSidW(sid, &mut wide) } == 0 {
            return "an unknown user".to_string();
        }
        let mut len = 0;
        // SAFETY: Windows returns a NUL-terminated string.
        while unsafe { *wide.add(len) } != 0 {
            len += 1;
        }
        let text = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(wide, len) });
        unsafe { LocalFree(wide.cast()) };
        text
    }

    #[cfg(test)]
    mod tests {
        use std::os::windows::io::AsRawHandle;

        use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};
        use windows_sys::Win32::Foundation::{HANDLE, LocalFree};
        use windows_sys::Win32::Security::Authorization::ConvertStringSidToSidW;
        use windows_sys::Win32::Security::PSID;

        use super::super::Refusal;
        use super::{verify_against, verify_pipe_server};

        /// A server and a client on a fresh pipe, both made by this process.
        fn connected_pair() -> (
            tokio::net::windows::named_pipe::NamedPipeServer,
            tokio::net::windows::named_pipe::NamedPipeClient,
        ) {
            let name = crate::unique_pipe_name("identity");
            let server = ServerOptions::new().create(&name).unwrap();
            let client = ClientOptions::new().open(&name).unwrap();
            (server, client)
        }

        #[tokio::test]
        async fn a_pipe_served_by_this_user_is_trusted() {
            let (_server, client) = connected_pair();
            verify_pipe_server(&client).expect("our own server should pass");
        }

        #[tokio::test]
        async fn a_pipe_served_by_anyone_else_is_refused_and_named() {
            // Everyone (S-1-1-0) stands in for the user the client expected:
            // the real server, running as us, is then a stranger to it.
            let (_server, client) = connected_pair();
            let text: Vec<u16> = "S-1-1-0\0".encode_utf16().collect();
            let mut everyone: PSID = std::ptr::null_mut();
            // SAFETY: a NUL-terminated SID string and a valid out-pointer.
            assert_ne!(
                unsafe { ConvertStringSidToSidW(text.as_ptr(), &mut everyone) },
                0
            );

            let result = verify_against(client.as_raw_handle() as HANDLE, everyone);
            // SAFETY: allocated by ConvertStringSidToSidW, freed once.
            unsafe { LocalFree(everyone.cast()) };

            match result {
                Err(Refusal::Foreign(owner)) => {
                    assert!(owner.starts_with("S-1-5-"), "named as a SID: {owner}")
                }
                other => panic!("expected a refusal naming the server's user, got {other:?}"),
            }
        }
    }
}

#[cfg(unix)]
mod unix {
    use tokio::net::UnixStream;

    use super::Refusal;

    /// Check that the process serving `stream` runs as the same user as this
    /// one. The kernel records the peer's credentials when the connection is
    /// made (`SO_PEERCRED` on Linux, `getpeereid` on macOS), so this reads a
    /// fact about the connection rather than asking the peer.
    pub(crate) fn verify_socket_server(stream: &UnixStream) -> Result<(), Refusal> {
        let peer = stream.peer_cred().map_err(Refusal::Unverified)?;
        // SAFETY: `geteuid` has no preconditions and cannot fail.
        check_uid(peer.uid(), unsafe { libc::geteuid() })
    }

    pub(super) fn check_uid(server: u32, me: u32) -> Result<(), Refusal> {
        if server == me {
            Ok(())
        } else {
            Err(Refusal::Foreign(format!("uid {server}")))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::super::Refusal;
        use super::{check_uid, verify_socket_server};

        #[tokio::test]
        async fn a_socket_served_by_this_user_is_trusted() {
            let path = crate::unique_pipe_name("identity");
            let listener = tokio::net::UnixListener::bind(&path).unwrap();
            let client = tokio::net::UnixStream::connect(&path).await.unwrap();
            let _accepted = listener.accept().await.unwrap();
            verify_socket_server(&client).expect("our own server should pass");
            let _ = std::fs::remove_file(&path);
        }

        #[test]
        fn a_socket_served_by_another_uid_is_refused_and_named() {
            match check_uid(1001, 1000) {
                Err(Refusal::Foreign(owner)) => assert_eq!(owner, "uid 1001"),
                other => panic!("expected a refusal, got {other:?}"),
            }
            assert!(check_uid(1000, 1000).is_ok());
        }
    }
}
