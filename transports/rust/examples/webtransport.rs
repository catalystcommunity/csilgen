//! Connect a host WebTransport session to the synchronous datagram API.
//! The host supplies the send and receive functions for one session.
//! Return None only when the session closes.

use csilgen_transport::{
    Result, TransportError, carrier::DatagramCarrier, datagrams::CompactDatagram,
};

struct WebTransport<S, R> {
    max: usize,
    send: S,
    receive: R,
}

impl<S, R> DatagramCarrier for WebTransport<S, R>
where
    S: FnMut(&[u8]) -> Result<()>,
    R: FnMut() -> Result<Option<Vec<u8>>>,
{
    fn send_datagram(&mut self, bytes: &[u8]) -> Result<()> {
        check_size(bytes, self.max)?;
        (self.send)(bytes)
    }

    fn recv_datagram(&mut self) -> Result<Option<Vec<u8>>> {
        let packet = (self.receive)()?;
        if let Some(bytes) = &packet {
            check_size(bytes, self.max)?;
        }
        Ok(packet)
    }
}

fn check_size(bytes: &[u8], max: usize) -> Result<()> {
    if bytes.len() > max {
        return Err(TransportError::FrameTooLarge {
            got: bytes.len(),
            max,
        });
    }
    Ok(())
}

fn main() -> Result<()> {
    // A local queue simulates a session with a 1000-byte datagram limit.
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let mut session = WebTransport {
        max: 1000,
        send: move |bytes: &[u8]| {
            tx.send(bytes.to_vec())
                .map_err(|e| TransportError::Carrier(e.to_string()))
        },
        receive: move || Ok(rx.recv().ok()),
    };
    let frame = CompactDatagram::new(1, 7, vec![0x81, 0x01]);
    session.send_datagram(&frame.encode_with_limit(session.max)?)?;
    let bytes = session
        .recv_datagram()?
        .expect("the queue contains one frame");
    assert_eq!(CompactDatagram::decode(&bytes)?, frame);
    Ok(())
}
