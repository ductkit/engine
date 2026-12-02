//! In-process `ControlSource` for tests: a handle sends, the engine side receives.

use async_trait::async_trait;
use tokio::sync::{Mutex, mpsc};

use crate::error::{PortError, PortErrorKind};
use crate::ports::control::{Command, ControlRequest, ControlSource};

/// The sending side. Clones send into the same channel.
#[derive(Clone)]
pub struct ControlHandle {
    tx: mpsc::Sender<ControlRequest>,
}

/// The receiving side, handed to the engine.
pub struct ChannelControl {
    rx: Mutex<mpsc::Receiver<ControlRequest>>,
}

pub fn control_channel() -> (ControlHandle, ChannelControl) {
    let (tx, rx) = mpsc::channel(16);
    (ControlHandle { tx }, ChannelControl { rx: Mutex::new(rx) })
}

impl ControlHandle {
    /// Sends `command` and waits for the engine's reply.
    pub async fn send(&self, command: Command) -> Result<(), String> {
        let (reply, answer) = tokio::sync::oneshot::channel();
        self.tx
            .send(ControlRequest { command, reply })
            .await
            .map_err(|_| "control channel closed".to_string())?;
        answer
            .await
            .map_err(|_| "the engine dropped the request without replying".to_string())?
    }
}

#[async_trait]
impl ControlSource for ChannelControl {
    async fn next(&self) -> Result<ControlRequest, PortError> {
        self.rx
            .lock()
            .await
            .recv()
            .await
            .ok_or_else(|| PortError::new(PortErrorKind::Unavailable, "control channel closed"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::control::{Command, ControlSource};

    #[tokio::test]
    async fn control_commands_get_their_reply() {
        let (handle, source) = control_channel();
        let engine = tokio::spawn(async move {
            let req = source.next().await.unwrap();
            assert_eq!(
                req.command,
                Command::Pause {
                    reason: "maintenance".into()
                }
            );
            req.reply.send(Err("already paused".into())).unwrap();
        });
        assert_eq!(
            handle
                .send(Command::Pause {
                    reason: "maintenance".into()
                })
                .await,
            Err("already paused".into())
        );
        engine.await.unwrap();
    }
}
