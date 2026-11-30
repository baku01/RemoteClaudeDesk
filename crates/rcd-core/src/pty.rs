//! The interactive terminal on the host: the user's default shell in a pseudo-terminal
//! (ConPTY on Windows), streamed to the controller as `PtyOutput` messages.

use std::io::{Read, Write};
use std::path::Path;
use std::sync::{mpsc as std_mpsc, Arc, Mutex};

use anyhow::{Context as _, Result};
use portable_pty::{native_pty_system, ChildKiller, CommandBuilder, MasterPty, PtySize};
use tokio::sync::mpsc::UnboundedSender;

use crate::protocol::Message;

pub struct Pty {
    input: std_mpsc::Sender<Vec<u8>>,
    master: Arc<Mutex<Box<dyn MasterPty + Send>>>,
    killer: Box<dyn ChildKiller + Send + Sync>,
}

impl Pty {
    /// Starts the shell; its output and exit go to `out` until the `Pty` is dropped.
    pub fn spawn(cols: u16, rows: u16, cwd: &Path, out: UnboundedSender<Message>) -> Result<Self> {
        let pair = native_pty_system()
            .openpty(size(cols, rows))
            .context("cannot open a pseudo-terminal")?;
        let mut cmd = CommandBuilder::new_default_prog();
        cmd.cwd(cwd);
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        let mut child = pair.slave.spawn_command(cmd).context("cannot start the shell")?;
        drop(pair.slave);

        let mut reader = pair.master.try_clone_reader()?;
        let mut writer = pair.master.take_writer()?;
        let killer = child.clone_killer();

        let output = out.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 16 * 1024];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if output.send(Message::PtyOutput { data: buf[..n].to_vec() }).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        std::thread::spawn(move || {
            let code = child.wait().ok().map(|s| s.exit_code());
            let _ = out.send(Message::PtyExit { code });
        });
        let (input, input_rx) = std_mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            for data in input_rx {
                if writer.write_all(&data).and_then(|_| writer.flush()).is_err() {
                    break;
                }
            }
        });

        Ok(Self {
            input,
            master: Arc::new(Mutex::new(pair.master)),
            killer,
        })
    }

    pub fn write(&self, data: Vec<u8>) {
        let _ = self.input.send(data);
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        if let Ok(master) = self.master.lock() {
            let _ = master.resize(size(cols, rows));
        }
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        let _ = self.killer.kill();
    }
}

fn size(cols: u16, rows: u16) -> PtySize {
    PtySize {
        rows: rows.max(1),
        cols: cols.max(1),
        pixel_width: 0,
        pixel_height: 0,
    }
}
