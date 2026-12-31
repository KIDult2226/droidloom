//! Presenter side of the Android drag channel.
//!
//! Android SystemUI exports an outgoing drag over `drag.sock` using the same
//! bounded clipboard framing (`hello`, `begin`, blob chunks, `end`). The
//! presenter answers with drag outcomes and, while an Android drag is active,
//! forwards Wayland drag targets to the originating Android task.

use super::{Event, Events, spawn_background, wire};
use droidloom_denial_ipc::identity::{aid, is_android};
use std::{
    fs,
    io,
    os::{
        fd::{AsRawFd, RawFd},
        unix::{
            fs::{FileTypeExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::PathBuf,
    sync::{Arc, mpsc},
};

pub(super) const ABI: u32 = 1;

pub(super) struct DragBridge {
    listener: UnixListener,
    socket_path: PathBuf,
    connection: u64,
    outbox: Option<mpsc::Sender<wire::Message>>,
    active_socket: Option<UnixStream>,
}

impl DragBridge {
    pub fn new(path: PathBuf) -> io::Result<Self> {
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_socket() => fs::remove_file(&path)?,
            Ok(_) => return Err(wire::invalid()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let listener = UnixListener::bind(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666))?;
        listener.set_nonblocking(true)?;
        eprintln!("DROIDLOOM_DRAG_ABI={ABI};");
        eprintln!("Droidloom drag-and-drop: listener ready");
        Ok(Self {
            listener,
            socket_path: path,
            connection: 0,
            outbox: None,
            active_socket: None,
        })
    }

    pub fn fd(&self) -> (RawFd, i16) {
        (self.listener.as_raw_fd(), libc::POLLIN)
    }

    pub fn pump(&mut self, events: &Events, directory: &Arc<tempfile::TempDir>) {
        while let Ok((socket, _)) = self.listener.accept() {
            if !is_android(&socket, aid::SYSTEM).unwrap_or(false) {
                continue;
            }
            if let Some(old) = self.active_socket.take() {
                let _ = old.shutdown(std::net::Shutdown::Both);
            }
            self.connection += 1;
            let connection = self.connection;
            let Ok(mut input) = socket.try_clone() else {
                continue;
            };
            let Ok(mut output) = socket.try_clone() else {
                continue;
            };
            let Ok(close) = socket.try_clone() else {
                continue;
            };
            let (tx, rx) = mpsc::channel::<wire::Message>();
            let writer_events = events.clone();
            spawn_background("dl-drag-write", move || {
                let mut result = wire::send_message(
                    &mut output,
                    &wire::Message::Hello { abi: ABI },
                );
                while result.is_ok() {
                    let Ok(message) = rx.recv() else {
                        break;
                    };
                    result = wire::send_message(&mut output, &message);
                }
                let _ = close.shutdown(std::net::Shutdown::Both);
                writer_events.send(Event::DragDisconnected(connection));
            });
            let reader_events = events.clone();
            let dir = directory.path().to_path_buf();
            spawn_background("dl-drag-read", move || {
                let mut receiver = wire::Receiver::new(dir);
                let mut hello = false;
                loop {
                    match receiver.read(&mut input) {
                        Ok(Some(wire::Received::Message(wire::Message::Hello { abi })))
                            if !hello && abi == ABI =>
                        {
                            hello = true;
                        }
                        Ok(Some(wire::Received::Clip(clip))) if hello => {
                            reader_events
                                .send(Event::DragClip(connection, Ok(clip)));
                        }
                        Ok(Some(wire::Received::Message(wire::Message::SourceCancel { id })))
                            if hello =>
                        {
                            reader_events
                                .send(Event::DragCancel(connection, id));
                        }
                        Ok(Some(_)) if hello => {}
                        Ok(Some(_)) => break,
                        Ok(None) if hello => {}
                        Ok(None) => break,
                        Err(error) => {
                            reader_events.send(Event::DragClip(connection, Err(error)));
                            break;
                        }
                    }
                }
                let _ = input.shutdown(std::net::Shutdown::Both);
                reader_events.send(Event::DragDisconnected(connection));
            });
            eprintln!("Droidloom drag-and-drop: Android connected");
            self.active_socket = Some(socket);
            self.outbox = Some(tx);
        }
    }

    pub fn connection(&self) -> u64 {
        self.connection
    }

    pub fn send(&self, message: wire::Message) -> bool {
        self.outbox
            .as_ref()
            .is_some_and(|tx| tx.send(message).is_ok())
    }

    pub fn disconnect(&mut self, connection: u64) {
        if connection != self.connection {
            return;
        }
        self.outbox = None;
        if let Some(socket) = self.active_socket.take() {
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }
    }
}

impl Drop for DragBridge {
    fn drop(&mut self) {
        self.outbox = None;
        if let Some(socket) = self.active_socket.take() {
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }
        let _ = fs::remove_file(&self.socket_path);
    }
}
