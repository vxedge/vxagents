//! A CAN frame, and its form on a SocketCAN socket (`struct can_frame`, `struct canfd_frame`).

/// Bytes of a classic frame on a socket (`CAN_MTU`).
pub const CLASSIC_SIZE: usize = 16;
/// Bytes of a CAN FD frame on a socket (`CANFD_MTU`).
pub const FD_SIZE: usize = 72;
/// The most payload a frame carries.
pub const MAX_DATA: usize = 64;

const DATA_AT: usize = 8;
const EXTENDED: u32 = 0x8000_0000;
const REMOTE: u32 = 0x4000_0000;
const ERROR: u32 = 0x2000_0000;
const ID_BITS: u32 = 0x1FFF_FFFF;
pub const STANDARD_MAX: u32 = 0x7FF;

const BRS: u8 = 0x01;
const ESI: u8 = 0x02;
/// Linux marks a CAN FD frame with this as well as with its size.
const FDF: u8 = 0x04;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Classic,
    Fd {
        /// Bit-rate switch.
        brs: bool,
        /// Error-state indicator: the sender is error-passive.
        esi: bool,
    },
}

/// One frame. An extended and a standard id with the same number are different ids.
#[derive(Debug, Clone, Copy)]
pub struct Frame {
    pub id: u32,
    pub extended: bool,
    /// A remote-transmission request, which only classic CAN has.
    pub remote: bool,
    pub format: Format,
    len: u8,
    data: [u8; MAX_DATA],
}

/// Whether a frame of that format can carry exactly `len` bytes.
pub fn is_length(fd: bool, len: usize) -> bool {
    len <= 8 || fd && matches!(len, 12 | 16 | 20 | 24 | 32 | 48 | 64)
}

impl Frame {
    /// `None` when no CAN frame has that id, length or combination of flags.
    pub fn new(
        id: u32,
        extended: bool,
        remote: bool,
        format: Format,
        payload: &[u8],
    ) -> Option<Self> {
        let fd = format != Format::Classic;
        let id_max = if extended { ID_BITS } else { STANDARD_MAX };
        if id > id_max || !is_length(fd, payload.len()) || fd && remote {
            return None;
        }
        let mut data = [0; MAX_DATA];
        data[..payload.len()].copy_from_slice(payload);
        Some(Self {
            id,
            extended,
            remote,
            format,
            len: payload.len() as u8,
            data,
        })
    }

    pub fn payload(&self) -> &[u8] {
        &self.data[..usize::from(self.len)]
    }

    pub fn is_fd(&self) -> bool {
        self.format != Format::Classic
    }

    /// Read a frame as a raw CAN socket returns it: the size tells the format. `None` for an
    /// error report, which is not a frame from the bus, and for anything else that is not one.
    pub fn from_socket(raw: &[u8]) -> Option<Self> {
        let word = u32::from_ne_bytes(raw.get(..4)?.try_into().ok()?);
        let (len, flags) = (usize::from(*raw.get(4)?), *raw.get(5)?);
        let format = match raw.len() {
            CLASSIC_SIZE => Format::Classic,
            FD_SIZE => Format::Fd {
                brs: flags & BRS != 0,
                esi: flags & ESI != 0,
            },
            _ => return None,
        };
        if word & ERROR != 0 {
            return None;
        }
        Self::new(
            word & ID_BITS,
            word & EXTENDED != 0,
            word & REMOTE != 0,
            format,
            raw.get(DATA_AT..DATA_AT + len)?,
        )
    }

    /// Write the frame as a raw CAN socket takes it, and return its size.
    pub fn to_socket(&self, out: &mut [u8; FD_SIZE]) -> usize {
        out.fill(0);
        let word = self.id | flag(self.extended, EXTENDED) | flag(self.remote, REMOTE);
        out[..4].copy_from_slice(&word.to_ne_bytes());
        out[4] = self.len;
        out[DATA_AT..DATA_AT + usize::from(self.len)].copy_from_slice(self.payload());
        match self.format {
            Format::Classic => CLASSIC_SIZE,
            Format::Fd { brs, esi } => {
                out[5] = FDF | if brs { BRS } else { 0 } | if esi { ESI } else { 0 };
                FD_SIZE
            }
        }
    }
}

fn flag(set: bool, bit: u32) -> u32 {
    if set { bit } else { 0 }
}

impl PartialEq for Frame {
    fn eq(&self, other: &Self) -> bool {
        (self.id, self.extended, self.remote, self.format)
            == (other.id, other.extended, other.remote, other.format)
            && self.payload() == other.payload()
    }
}

impl Eq for Frame {}

#[cfg(test)]
mod tests {
    use super::*;

    const FD: Format = Format::Fd {
        brs: true,
        esi: false,
    };

    #[test]
    fn frames_survive_the_socket_form() {
        for frame in [
            Frame::new(0x123, false, false, Format::Classic, &[1, 2, 3]),
            Frame::new(0x123, true, false, Format::Classic, &[]),
            Frame::new(0x123, false, true, Format::Classic, &[]),
            Frame::new(0x1ABC_DEF0, true, false, FD, &[7; 64]),
            Frame::new(
                1,
                false,
                false,
                Format::Fd {
                    brs: false,
                    esi: true,
                },
                &[9; 12],
            ),
        ] {
            let frame = frame.unwrap();
            let mut raw = [0xFF; FD_SIZE];
            let size = frame.to_socket(&mut raw);
            assert_eq!(size, if frame.is_fd() { FD_SIZE } else { CLASSIC_SIZE });
            assert_eq!(Frame::from_socket(&raw[..size]), Some(frame));
        }
    }

    #[test]
    fn impossible_frames_are_refused() {
        assert!(Frame::new(0x800, false, false, Format::Classic, &[]).is_none());
        assert!(Frame::new(0x2000_0000, true, false, Format::Classic, &[]).is_none());
        assert!(Frame::new(1, false, false, Format::Classic, &[0; 9]).is_none());
        assert!(Frame::new(1, false, false, FD, &[0; 9]).is_none());
        assert!(Frame::new(1, false, true, FD, &[]).is_none());
    }

    #[test]
    fn a_socket_read_that_is_no_frame_is_none() {
        let mut raw = [0u8; FD_SIZE];
        raw[4] = 65;
        assert!(Frame::from_socket(&raw).is_none(), "longer than its buffer");
        assert!(Frame::from_socket(&raw[..20]).is_none(), "no frame's size");
        assert!(Frame::from_socket(&[]).is_none());
        let mut error = [0u8; CLASSIC_SIZE];
        error[..4].copy_from_slice(&ERROR.to_ne_bytes());
        assert!(Frame::from_socket(&error).is_none(), "an error report");
    }
}
