//! Raw CAN sockets, and a receive that also reports what the kernel dropped.

use std::io::{self, IoSliceMut, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::time::Duration;

use nix::sys::socket::{ControlMessageOwned, MsgFlags, recvmsg, setsockopt, sockopt};
use socketcan::{CanFdSocket, CanFilter, Socket, SocketOptions};

use crate::frame::{FD_SIZE, Frame};

/// How often to look for an interface that is not there.
pub const REOPEN_INTERVAL: Duration = Duration::from_millis(50);

const EXTENDED: u32 = 0x8000_0000;
/// Every bit of an id and its extended flag. The remote flag is left out, so a remote frame with
/// a routed id arrives and is counted.
const ID_MASK: u32 = EXTENDED | 0x1FFF_FFFF;

/// Which frames the kernel hands to a socket.
pub enum Accept {
    /// Those with one of the ids.
    Only(Vec<(u32, bool)>),
    /// Those with none of them.
    AllBut(Vec<(u32, bool)>),
}

/// Whether an error means the socket lost its interface: it went down, was removed, or the
/// socket was unbound when the pair it was on went away. Only a new socket helps, since the
/// kernel also drops the old one's filters.
pub fn lost_interface(e: &io::Error) -> bool {
    use nix::errno::Errno;
    e.raw_os_error()
        .map(Errno::from_raw)
        .is_some_and(|e| matches!(e, Errno::ENODEV | Errno::ENETDOWN | Errno::ENXIO))
}

/// The receiving end of a CAN interface.
pub fn open_receiver(interface: &str, accept: &Accept) -> io::Result<Receiver<CanFdSocket>> {
    let socket = CanFdSocket::open(interface)?;
    let filter = |inverted: bool, &(id, extended): &(u32, bool)| {
        let id = id | if extended { EXTENDED } else { 0 };
        if inverted {
            CanFilter::new_inverted(id, ID_MASK)
        } else {
            CanFilter::new(id, ID_MASK)
        }
    };
    match accept {
        Accept::Only(ids) => {
            socket.set_filters(&ids.iter().map(|id| filter(false, id)).collect::<Vec<_>>())?;
        }
        Accept::AllBut(ids) if ids.is_empty() => {}
        Accept::AllBut(ids) => {
            // A frame must match every filter, so none of the ids.
            socket.set_join_filters(true)?;
            socket.set_filters(&ids.iter().map(|id| filter(true, id)).collect::<Vec<_>>())?;
        }
    }
    Receiver::new(socket)
}

/// [`open_receiver`], waiting for the interface for as long as it takes.
pub fn wait_receiver(interface: &str, accept: &Accept) -> Receiver<CanFdSocket> {
    let mut told = false;
    loop {
        match open_receiver(interface, accept) {
            Ok(receiver) => return receiver,
            Err(e) if !told => {
                told = true;
                tracing::warn!(interface, error = %e, "waiting for the CAN interface");
            }
            Err(_) => {}
        }
        std::thread::sleep(REOPEN_INTERVAL);
    }
}

/// The sending end of a CAN interface. It receives nothing, and what it sends is not looped back
/// to this host's own sockets: only the bus gets it.
pub struct Sender {
    interface: String,
    socket: Option<CanFdSocket>,
}

impl Sender {
    /// It opens on the first send, so an interface that is not there yet is not an error.
    pub fn new(interface: &str) -> Self {
        Self {
            interface: interface.to_string(),
            socket: None,
        }
    }

    /// Send one frame. After the interface was lost, each send tries a new socket once.
    /// Returns whether this send opened one.
    pub fn send(&mut self, frame: &Frame) -> io::Result<bool> {
        let mut raw = [0; FD_SIZE];
        let size = frame.to_socket(&mut raw);
        let lost = match &mut self.socket {
            None => true,
            Some(socket) => match socket.write(&raw[..size]) {
                Ok(_) => return Ok(false),
                Err(e) if lost_interface(&e) => true,
                Err(e) => return Err(e),
            },
        };
        if lost {
            self.socket = None;
        }
        let mut socket = CanFdSocket::open(&self.interface)?;
        socket.set_filter_drop_all()?;
        socket.set_loopback(false)?;
        let sent = socket.write(&raw[..size]);
        self.socket = Some(socket);
        sent.map(|_| true)
    }
}

/// A socket read one message at a time, with the kernel's count of those it dropped because the
/// socket's queue was full (`SO_RXQ_OVFL`).
pub struct Receiver<S> {
    socket: S,
    control: Vec<u8>,
    dropped: u32,
}

/// One message read.
pub struct Received {
    pub size: usize,
    /// Messages dropped since the last one read.
    pub dropped: u32,
}

impl<S: AsFd> Receiver<S> {
    pub fn new(socket: S) -> io::Result<Self> {
        setsockopt(&socket, sockopt::RxqOvfl, &1)?;
        Ok(Self {
            socket,
            control: nix::cmsg_space!(u32),
            dropped: 0,
        })
    }

    pub fn socket(&self) -> &S {
        &self.socket
    }

    /// Block for the next message. One longer than `buffer` is cut to its size.
    pub fn receive(&mut self, buffer: &mut [u8]) -> io::Result<Received> {
        let fd = self.socket.as_fd().as_raw_fd();
        let mut parts = [IoSliceMut::new(buffer)];
        let message = recvmsg::<()>(fd, &mut parts, Some(&mut self.control), MsgFlags::empty())?;
        // The kernel sends its running total, and only once it is not zero.
        let total = message.cmsgs()?.find_map(|c| match c {
            ControlMessageOwned::RxqOvfl(total) => Some(total),
            _ => None,
        });
        let total = total.unwrap_or(self.dropped);
        let dropped = total.wrapping_sub(self.dropped);
        let size = message.bytes;
        self.dropped = total;
        Ok(Received { size, dropped })
    }
}
