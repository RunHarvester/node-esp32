//! Serial console input: lines become `Command`s (dev provisioning and settings).

use std::{
    io::{ErrorKind, Read},
    thread,
    time::Duration,
};

use rh_fw_logic::serial::{self, Command};
use tokio::sync::mpsc::{self, UnboundedReceiver};

/// Commands arrive on a channel that works with and without a runtime: `try_recv` before it exists, `recv().await`
/// inside it.
pub fn spawn() -> UnboundedReceiver<Command> {
    let (tx, rx) = mpsc::unbounded_channel();

    thread::Builder::new()
        .name("console".into())
        .stack_size(8192)
        .spawn(move || {
            let mut line = Vec::new();
            let mut byte = [0u8; 1];

            loop {
                // The UART/USB VFS without a driver answers 0 or EWOULDBLOCK when nothing arrived: poll.
                match std::io::stdin().lock().read(&mut byte) {
                    Ok(1) if byte[0] == b'\n' || byte[0] == b'\r' => {
                        let text = String::from_utf8_lossy(&line).into_owned();

                        line.clear();

                        if let Some(command) = serial::parse(&text) {
                            if tx.send(command).is_err() {
                                return;
                            }
                        }
                    }
                    Ok(1) if line.len() < 2048 => line.push(byte[0]),
                    Ok(1) => {}
                    Ok(_) => thread::sleep(Duration::from_millis(20)),
                    Err(error) if error.kind() == ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(20)),
                    Err(_) => thread::sleep(Duration::from_millis(200)),
                }
            }
        })
        .expect("spawn console thread");

    rx
}
