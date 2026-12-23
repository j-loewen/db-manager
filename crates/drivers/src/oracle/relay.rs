//! Oracle's driver cannot stop a running statement. It talks to the server
//! through this relay, which can put the signal to stop between its packets.

use std::io::{BufReader, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

struct Up {
    server: TcpStream,
    client: Option<TcpStream>,
    /// Lengths have four bytes and not two; the server decides it.
    long: bool,
}

#[derive(Clone)]
pub struct Relay {
    up: Arc<Mutex<Up>>,
    pub port: u16,
}

/// The length of a packet by its first bytes, and whether that has four.
fn length(head: [u8; 4]) -> (usize, bool) {
    let short = usize::from(u16::from_be_bytes([head[0], head[1]]));
    // Four bytes would mean half a megabyte or more, which is never sent.
    if short >= 8 && head[2] == 0 && head[3] == 0 { (short, false) } else { (u32::from_be_bytes(head) as usize, true) }
}

impl Relay {
    /// Listens on this computer only, for one connection.
    pub fn start(server: TcpStream) -> std::io::Result<Relay> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        let _ = server.set_nodelay(true);
        let up = Arc::new(Mutex::new(Up { server: server.try_clone()?, client: None, long: false }));
        let relay = Relay { up, port };
        let own = relay.clone();
        std::thread::Builder::new().name("oracle-relay".into()).spawn(move || {
            if let Ok((client, _)) = listener.accept() {
                drop(listener);
                let _ = client.set_nodelay(true);
                let _ = own.run(client, server);
            }
            own.close();
        })?;
        Ok(relay)
    }

    fn run(&self, client: TcpStream, mut server: TcpStream) -> std::io::Result<()> {
        self.lock().client = Some(client.try_clone()?);
        let mut down = client.try_clone()?;
        let own = self.clone();
        std::thread::Builder::new().name("oracle-relay".into()).spawn(move || {
            let mut buf = vec![0; 64 * 1024];
            while let Ok(n @ 1..) = server.read(&mut buf) {
                if down.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
            own.close();
        })?;
        let mut client = BufReader::with_capacity(64 * 1024, client);
        let mut packet = Vec::new();
        loop {
            let mut head = [0; 4];
            client.read_exact(&mut head)?;
            let (len, long) = length(head);
            packet.clear();
            packet.extend_from_slice(&head);
            packet.resize(len.max(4), 0);
            client.read_exact(&mut packet[4..])?;
            let mut up = self.lock();
            up.long = long;
            up.server.write_all(&packet)?;
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Up> {
        self.up.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Asks the server to end what it is doing. When it does nothing, it
    /// ends what it is asked to do next.
    pub fn interrupt(&self) {
        let mut up = self.lock();
        let packet: [u8; 11] =
            if up.long { [0, 0, 0, 11, 12, 0, 0, 0, 1, 0, 3] } else { [0, 11, 0, 0, 12, 0, 0, 0, 1, 0, 3] };
        let _ = up.server.write_all(&packet);
    }

    /// Ends both connections, also while the driver waits.
    pub fn close(&self) {
        let up = self.lock();
        let _ = up.server.shutdown(Shutdown::Both);
        if let Some(c) = &up.client {
            let _ = c.shutdown(Shutdown::Both);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::length;

    #[test]
    fn lengths() {
        assert_eq!(length([0, 74, 0, 0]), (74, false));
        assert_eq!(length([0, 0, 0x20, 0]), (8192, true));
        assert_eq!(length([0, 0, 0, 11]), (11, true));
    }
}
