// SPDX-License-Identifier: MIT
//! Serving a local repository to the transfer of the same process
//! ([`FetchOptions::in_process_local`](crate::FetchOptions::in_process_local)):
//! the library runs the in-process `upload-pack` on a thread, connected to
//! the client through in-memory pipes, instead of starting
//! `git-upload-pack`.

use std::io::{self, Read, Write};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};

use crate::repository::Env;
use crate::serve::{self, Protocol, UploadPackOptions};
use crate::{Cancel, ConnectRequest, Connector, OpenOptions, RemoteService, Streams};

/// The reading end of an in-memory pipe; end of file once the writer is
/// dropped.
struct PipeReader {
    rx: Receiver<Vec<u8>>,
    buf: Vec<u8>,
    pos: usize,
}

/// The writing end of an in-memory pipe; writing fails once the reader is
/// dropped.
struct PipeWriter {
    tx: Sender<Vec<u8>>,
}

fn pipe() -> (PipeReader, PipeWriter) {
    let (tx, rx) = channel();
    (
        PipeReader {
            rx,
            buf: Vec::new(),
            pos: 0,
        },
        PipeWriter { tx },
    )
}

impl Read for PipeReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.pos == self.buf.len() {
            match self.rx.recv() {
                Ok(chunk) => {
                    self.buf = chunk;
                    self.pos = 0;
                }
                Err(_) => return Ok(0),
            }
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

impl Write for PipeWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.tx
            .send(data.to_vec())
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Opens the repository of a request (an empty host: a local path) with
/// the environment of the client and serves `upload-pack` on a thread.
struct LocalServer {
    env: Arc<Env>,
    cancel: Cancel,
}

impl Connector for LocalServer {
    fn connect(&self, request: &ConnectRequest) -> io::Result<Streams> {
        if request.service != RemoteService::UploadPack {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "only upload-pack is served in process",
            ));
        }
        let mut open = OpenOptions::new();
        open.env = Arc::clone(&self.env);
        let repo = open.open(&request.path).map_err(io::Error::other)?;
        let protocol = Protocol::from_git_protocol(request.git_protocol.as_deref());
        let cancel = self.cancel.clone();
        let (client_in, server_out) = pipe();
        let (server_in, client_out) = pipe();
        std::thread::spawn(move || {
            let options = UploadPackOptions {
                protocol,
                ..UploadPackOptions::default()
            };
            // A client that hangs up early ends the call with an error
            // nobody is waiting for.
            let _ = serve::upload_pack(&repo, &options, server_in, server_out, &cancel);
        });
        Ok(Streams::new(client_in, client_out))
    }
}

/// The connector for local repositories of a transfer with `env`.
pub(super) fn connector(env: Arc<Env>, cancel: Option<Cancel>) -> Arc<dyn Connector> {
    Arc::new(LocalServer {
        env,
        cancel: cancel.unwrap_or_default(),
    })
}
