use std::io;

#[cfg(windows)]
mod platform {
    use super::io;
    use std::{fs, path::PathBuf};
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};
    use windows_sys::Win32::{
        Foundation::{CloseHandle, LocalFree},
        Security::{
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            },
            GetTokenInformation, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };

    pub type Client = tokio::net::windows::named_pipe::NamedPipeClient;
    pub struct Address(String);
    pub struct Listener {
        address: String,
        descriptor: Descriptor,
        next: NamedPipeServer,
    }

    struct Descriptor(*mut std::ffi::c_void);
    // The descriptor is immutable and is owned by the listener.
    unsafe impl Send for Descriptor {}

    pub fn runtime_dir() -> io::Result<PathBuf> {
        let directory = std::env::temp_dir().join("mcp-lazy-proxy-groups-v1");
        fs::create_dir_all(&directory)?;
        fs::canonicalize(directory)
    }
    impl Drop for Descriptor {
        fn drop(&mut self) {
            unsafe { LocalFree(self.0) };
        }
    }

    impl Descriptor {
        fn current_user() -> io::Result<Self> {
            unsafe {
                let mut token = std::ptr::null_mut();
                if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                    return Err(io::Error::last_os_error());
                }
                let mut bytes = 0;
                GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut bytes);
                let mut buffer = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
                let ok = GetTokenInformation(
                    token,
                    TokenUser,
                    buffer.as_mut_ptr().cast(),
                    bytes,
                    &mut bytes,
                );
                let error = io::Error::last_os_error();
                CloseHandle(token);
                if ok == 0 {
                    return Err(error);
                }
                let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
                let mut sid = std::ptr::null_mut();
                if ConvertSidToStringSidW(user.User.Sid, &mut sid) == 0 {
                    return Err(io::Error::last_os_error());
                }
                let len = (0..).find(|i| *sid.add(*i) == 0).unwrap();
                let sid_text = String::from_utf16_lossy(std::slice::from_raw_parts(sid, len));
                LocalFree(sid.cast());
                let sddl: Vec<_> = format!("D:P(A;;GA;;;{sid_text})")
                    .encode_utf16()
                    .chain([0])
                    .collect();
                let mut descriptor = std::ptr::null_mut();
                if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl.as_ptr(),
                    1,
                    &mut descriptor,
                    std::ptr::null_mut(),
                ) == 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(Self(descriptor))
            }
        }

        fn pipe(&self, address: &str, first: bool) -> io::Result<NamedPipeServer> {
            let mut attributes = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: self.0,
                bInheritHandle: 0,
            };
            // CreateNamedPipe copies the descriptor before returning.
            unsafe {
                ServerOptions::new()
                    .first_pipe_instance(first)
                    .reject_remote_clients(true)
                    .create_with_security_attributes_raw(
                        address,
                        (&mut attributes as *mut SECURITY_ATTRIBUTES).cast(),
                    )
            }
        }
    }

    impl Address {
        pub fn new(_root: &std::path::Path, key: &str) -> Self {
            Self(format!(r"\\.\pipe\mcp-lazy-{key}"))
        }
        pub fn listen(&self) -> io::Result<Listener> {
            let descriptor = Descriptor::current_user()?;
            let next = descriptor.pipe(&self.0, true)?;
            Ok(Listener {
                address: self.0.clone(),
                descriptor,
                next,
            })
        }
        pub async fn connect(&self) -> io::Result<Client> {
            match ClientOptions::new().open(&self.0) {
                Err(e) if e.raw_os_error() == Some(231) => Err(io::ErrorKind::WouldBlock.into()),
                result => result,
            }
        }
    }

    impl Listener {
        pub async fn accept(&mut self) -> io::Result<NamedPipeServer> {
            self.next.connect().await?;
            let next = self.descriptor.pipe(&self.address, false)?;
            Ok(std::mem::replace(&mut self.next, next))
        }
    }
}

#[cfg(unix)]
mod platform {
    use super::io;
    use std::{
        fs,
        os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt},
        path::PathBuf,
    };
    use tokio::net::{UnixListener, UnixStream};

    pub type Client = UnixStream;
    pub struct Address(PathBuf);
    pub struct Listener(UnixListener, PathBuf);

    pub fn runtime_dir() -> io::Result<PathBuf> {
        let uid = unsafe { libc::geteuid() };
        // Keep the address within the platform's sockaddr_un limit.
        let root = std::path::Path::new("/tmp").join(format!("mcp-lazy-{uid}"));
        match fs::DirBuilder::new().mode(0o700).create(&root) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e),
        }
        let metadata = fs::symlink_metadata(&root)?;
        if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unsafe MCP IPC directory",
            ));
        }
        Ok(root)
    }

    impl Address {
        pub fn new(root: &std::path::Path, key: &str) -> Self {
            Self(root.join(format!("{key}.sock")))
        }
        pub fn listen(&self) -> io::Result<Listener> {
            match fs::symlink_metadata(&self.0) {
                Ok(meta) if meta.file_type().is_socket() => fs::remove_file(&self.0)?,
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "MCP IPC path is not a socket",
                    ));
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e),
            }
            Ok(Listener(UnixListener::bind(&self.0)?, self.0.clone()))
        }
        pub async fn connect(&self) -> io::Result<Client> {
            UnixStream::connect(&self.0).await
        }
    }

    impl Listener {
        pub async fn accept(&mut self) -> io::Result<UnixStream> {
            self.0.accept().await.map(|(stream, _)| stream)
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.1);
        }
    }
}

pub use platform::{Address, Client, Listener, runtime_dir};
