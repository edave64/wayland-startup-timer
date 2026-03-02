use std::collections::VecDeque;
use std::fs::{metadata, remove_file, set_permissions};
use std::io::{IoSlice, IoSliceMut};
use std::os::fd::{AsRawFd, RawFd};
use std::os::linux::process::{ChildExt, CommandExt};
use std::os::unix::fs::{MetadataExt, chown};
use std::os::unix::net::{AncillaryData, SocketAncillary, UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, SystemTime};

use libc::{EPOLLIN, EPOLLRDHUP, c_int, epoll_event, epoll_wait};

use crate::wayland_processor;

pub fn start(tx: std::sync::mpsc::Sender<wayland_processor::Event>) {
    // Load wayland environment variables
    let original_wayland_display =
        std::env::var("WAYLAND_DISPLAY").expect("WAYLAND_DISPLAY not set");
    let xdg_runtime_dir = std::env::var("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR not set");

    // The name of our new wayland socket. Chosen in a way to avoid conficts, but also comply with
    // some appArmor rules in snap packages.
    let proxy_name = format!("wayland-{}", std::process::id().saturating_add(1000));
    let new_socket_path = PathBuf::from(&xdg_runtime_dir).join(&proxy_name);
    let old_socket_path = PathBuf::from(&xdg_runtime_dir).join(&original_wayland_display);

    let client_socket = UnixListener::bind(&new_socket_path).expect("Failed to bind to new socket");
    let res = client_socket.set_nonblocking(true);
    if let Err(e) = res {
        eprintln!("Failed to set client socket to non-blocking: {}", e);
    }

    // To blend in seamlessly, we copy over the permissions and ownership of the old socket
    let metadata = metadata(&old_socket_path);
    if let Ok(metadata) = metadata {
        let res = set_permissions(&new_socket_path, metadata.permissions());
        if let Err(e) = res {
            eprintln!("Failed to set permissions on new socket: {}", e);
        }
        let uid = metadata.uid();
        let gid = metadata.gid();
        let res = chown(&new_socket_path, Some(uid), Some(gid));
        if let Err(e) = res {
            eprintln!("Failed to set ownership on new socket: {}", e);
        }
    } else {
        eprintln!(
            "Failed to get metadata for old socket: {}. Permissions may be incorrect.",
            metadata.err().unwrap()
        );
    }

    let _binding = OwnedSocketBinding {
        path: new_socket_path,
    };

    let args: Vec<String> = std::env::args().collect();

    let poller = Poller::new();

    poller.add(client_socket.as_raw_fd());

    let mut connection_id = 0;

    // Spawn child process with our wayland proxy socket
    let mut child = Command::new(&args[1])
        .args(&args[2..])
        .env("WAYLAND_DISPLAY", proxy_name)
        .create_pidfd(true)
        .spawn()
        .expect("failed to execute child");

    tx.send(wayland_processor::Event::new(
        0,
        wayland_processor::EventType::ProcessStarted,
        SystemTime::now(),
        Vec::new(),
    ))
    .expect("Failed to send process started event");

    if let Ok(pidfd) = child.pidfd() {
        poller.add(pidfd.as_raw_fd());
    } else {
        eprintln!("Failed to get PIDFD for child process");
    }

    let mut connections = Vec::new();

    while is_child_process_running(&mut child) || !connections.is_empty() {
        if !connections.iter().any(|conn: &ProxiedConnection| {
            conn.to_client_buffer.len() + conn.to_compositor_buffer.len() > 0
        }) {
            poller.wait(Duration::from_secs(10));
        }
        // Accept new connections
        if let Ok((client, _)) = client_socket.accept() {
            eprintln!("PROXY: New client connected");
            let compositor_socket = UnixStream::connect(&old_socket_path)
                .expect("Failed to connect to real wayland compositor");
            let res = compositor_socket.set_nonblocking(true);
            if let Err(e) = res {
                eprintln!("Failed to set compositor socket to non-blocking: {}", e);
            }
            let res = client.set_nonblocking(true);
            if let Err(e) = res {
                eprintln!("Failed to set client socket to non-blocking: {}", e);
            }

            poller.add(client.as_raw_fd());
            poller.add(compositor_socket.as_raw_fd());

            let connection = ProxiedConnection {
                connection_id,
                client,
                compositor: compositor_socket,
                to_client_buffer: VecDeque::new(),
                to_compositor_buffer: VecDeque::new(),
                ..
            };
            connection_id += 1;
            connections.push(connection);
        }

        // Buffer incoming messages
        for connection in &mut connections {
            incomming(
                connection.connection_id,
                &mut connection.client,
                &mut connection.to_compositor_buffer,
                &mut connection.compositor,
                &mut connection.disconnected,
                &tx,
                wayland_processor::EventType::ToCompositor,
            );
            incomming(
                connection.connection_id,
                &mut connection.compositor,
                &mut connection.to_client_buffer,
                &mut connection.client,
                &mut connection.disconnected,
                &tx,
                wayland_processor::EventType::ToClient,
            );

            drain_buffer(
                &mut connection.client,
                &mut connection.to_client_buffer,
                &mut connection.disconnected,
            );
            drain_buffer(
                &mut connection.compositor,
                &mut connection.to_compositor_buffer,
                &mut connection.disconnected,
            );
        }

        connections.retain(|conn| !conn.can_drop());
    }
}

fn incomming(
    connection_id: u32,
    from: &mut UnixStream,
    to_buffer: &mut VecDeque<BufferedMessage>,
    to: &mut UnixStream,
    closed: &mut bool,
    side_channel: &std::sync::mpsc::Sender<wayland_processor::Event>,
    event_type: wayland_processor::EventType,
) {
    if *closed {
        return;
    }

    let mut buf = [0u8; 4096];
    let mut ancillary_buf = [0u8; 1024];
    let mut ancillary = SocketAncillary::new(&mut ancillary_buf);

    match from.recv_vectored_with_ancillary(&mut [IoSliceMut::new(&mut buf)], &mut ancillary) {
        Ok(n) => {
            let timestamp = SystemTime::now();
            if n == 0 {
                // Client disconnected
                eprintln!("PROXY: Client disconnected");
                *closed = true;
                return;
            }
            let _ = side_channel.send(wayland_processor::Event::new(
                connection_id,
                event_type,
                timestamp,
                buf[..n].to_vec(),
            ));
            if to_buffer.is_empty() {
                match to.send_vectored_with_ancillary(&[IoSlice::new(&buf[..n])], &mut ancillary) {
                    Ok(m) if m == n => {
                        // Message sent successfully, no need to buffer
                        return;
                    }
                    Ok(m) => {
                        // Partial message sent, buffer the remaining bytes
                        eprintln!(
                            "PROXY: Partial message sent ({} of {} bytes), buffering the rest",
                            m, n
                        );
                        to_buffer.push_back(BufferedMessage {
                            fds: Vec::new(),
                            bytes: buf[m..n].to_vec(),
                            offset: 0,
                        });
                        return;
                    }
                    _ => {}
                }
            }
            eprintln!("PROXY: Needed to buffer a message of size {}", n);
            let fds: Vec<RawFd> = ancillary
                .messages()
                .filter_map(|data| {
                    if let Ok(AncillaryData::ScmRights(scm_rights)) = data {
                        Some(scm_rights.into_iter().collect::<Vec<RawFd>>())
                    } else {
                        None
                    }
                })
                .flatten()
                .collect();
            to_buffer.push_back(BufferedMessage {
                fds,
                bytes: buf[..n].to_vec(),
                offset: 0,
            });
        }
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
            // No data available, just return and try again later
        }
        Err(e) => {
            eprintln!("PROXY: Failed to read from client socket: {}", e);
        }
    }
}

fn drain_buffer(
    to: &mut UnixStream,
    buffer: &mut VecDeque<BufferedMessage>,
    disconnected: &mut bool,
) {
    if *disconnected {
        return;
    }

    let mut ancillary_buf = [0u8; 1024];
    let mut ancillary = SocketAncillary::new(&mut ancillary_buf);

    while let Some(message) = buffer.pop_front() {
        // First send the fds
        if !message.fds.is_empty() {
            ancillary.add_fds(&message.fds);
        }

        // Then send the message bytes
        match to.send_vectored_with_ancillary(
            &[IoSlice::new(&message.bytes[message.offset..])],
            &mut ancillary,
        ) {
            Ok(n) => {
                if n < message.bytes.len() {
                    // Not all bytes were sent, put the message back with the remaining bytes
                    buffer.push_front(BufferedMessage {
                        fds: Vec::new(), // FDs have already been sent
                        bytes: message.bytes,
                        offset: message.offset + n,
                    });
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                // Socket is not ready for writing, put the message back and try again later
                buffer.push_front(message);
                break;
            }
            Err(e) => {
                eprintln!("PROXY: Failed to write to socket: {}", e);
                break;
            }
        }
    }
}

fn is_child_process_running(child: &mut std::process::Child) -> bool {
    !matches!(child.try_wait(), Ok(Some(_)))
}

struct ProxiedConnection {
    connection_id: u32,
    client: UnixStream,
    compositor: UnixStream,
    disconnected: bool = false,

    to_client_buffer: VecDeque<BufferedMessage>,
    to_compositor_buffer: VecDeque<BufferedMessage>,
}

impl ProxiedConnection {
    fn can_drop(&self) -> bool {
        self.disconnected
            && self.to_client_buffer.is_empty()
            && self.to_compositor_buffer.is_empty()
    }
}

struct BufferedMessage {
    fds: Vec<RawFd>,
    bytes: Vec<u8>,
    offset: usize,
}

struct Poller {
    epoll_fd: c_int,
}

// I didn't want to use anything non-std for this, but there doesn't seem to be any polling in
// there. Makes you wonder why they have non-blocking sockets at all.
// And the libraries I did find all wanted me to use their own types for everything.
impl Poller {
    fn new() -> Self {
        let epoll_fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if epoll_fd < 0 {
            panic!("Failed to create epoll instance");
        }
        Poller { epoll_fd }
    }

    fn add(&self, fd: RawFd) {
        let mut event = epoll_event {
            events: (EPOLLIN | EPOLLRDHUP) as u32,
            u64: fd as u64,
        };
        let res = unsafe { libc::epoll_ctl(self.epoll_fd, libc::EPOLL_CTL_ADD, fd, &mut event) };
        if res < 0 {
            panic!("Failed to add fd to epoll");
        }
    }

    fn wait(&self, timeout: std::time::Duration) {
        let mut events = [epoll_event { events: 0, u64: 0 }; 1024];
        unsafe {
            epoll_wait(
                self.epoll_fd,
                events.as_mut_ptr(),
                events.len() as i32,
                timeout.as_millis() as i32,
            )
        };
    }
}

struct OwnedSocketBinding {
    path: PathBuf,
}

impl Drop for OwnedSocketBinding {
    fn drop(&mut self) {
        remove_file(&self.path).expect("failed to unlink socket");
    }
}
