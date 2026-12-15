//! The one IEEE 1722-2016 form the gateway speaks: a UDP payload with the 4-byte encapsulation
//! number, an NTSCF header (version 0) and exactly one full ACF_CAN message.
//!
//! ```text
//!  0  encapsulation sequence number, 32 bits
//!  4  subtype 0x82 | sv 1, version 0, r 0, data length 11 bits | sequence number, 8 bits
//!  8  stream id, 64 bits
//! 16  type 1 (7 bits), length in 4-byte words (9 bits) | pad, mtv, rtr, eff, brs, fdf, esi | bus id
//! 20  message timestamp, 64 bits
//! 28  CAN id, 29 bits
//! 32  payload, padded to 4 bytes
//! ```
//!
//! Every field of a received packet is checked before use. The timestamp is sent as zero and not
//! valid, and ignored when received: nothing here compares clocks.

use crate::frame::{Format, Frame, MAX_DATA};

/// UDP port for IEEE 1722 encapsulation.
pub const UDP_PORT: u16 = 17220;

const ENCAPSULATION: usize = 4;
const NTSCF: usize = 12;
const ACF_CAN: usize = 16;
const HEADERS: usize = ENCAPSULATION + NTSCF + ACF_CAN;
/// The longest packet this form has.
pub const MAX_PACKET: usize = HEADERS + MAX_DATA;

const SUBTYPE_NTSCF: u8 = 0x82;
/// Stream id valid, version 0, reserved bit 0.
const STREAM_VALID_V0: u8 = 0x80;
const TYPE_CAN: u8 = 0x01;

const MTV_BIT: u8 = 0x20;
const RTR: u8 = 0x10;
const EFF: u8 = 0x08;
const BRS: u8 = 0x04;
const FDF: u8 = 0x02;
const ESI: u8 = 0x01;

/// Why a received packet was not used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Rejected {
    #[error("its {0} is wrong")]
    Malformed(&'static str),
    #[error("it belongs to another stream")]
    OtherStream,
}

/// Write `frame` as one packet into `out` and return its size.
pub fn encode(stream: u64, sequence: u32, frame: &Frame, out: &mut [u8; MAX_PACKET]) -> usize {
    let payload = frame.payload();
    let pad = payload.len().next_multiple_of(4) - payload.len();
    let message = ACF_CAN + payload.len() + pad;
    out.fill(0);
    out[..4].copy_from_slice(&sequence.to_be_bytes());
    out[4] = SUBTYPE_NTSCF;
    // At most 80, so the length's three high bits, in byte 5, are zero.
    out[5] = STREAM_VALID_V0;
    out[6] = message as u8;
    out[7] = sequence as u8;
    out[8..16].copy_from_slice(&stream.to_be_bytes());
    // At most 20 words, so the length's high bit, in byte 16, is zero.
    out[16] = TYPE_CAN << 1;
    out[17] = (message / 4) as u8;
    let mut flags = (pad as u8) << 6;
    if frame.remote {
        flags |= RTR;
    }
    if frame.extended {
        flags |= EFF;
    }
    if let Format::Fd { brs, esi } = frame.format {
        flags |= FDF | if brs { BRS } else { 0 } | if esi { ESI } else { 0 };
    }
    out[18] = flags;
    out[28..32].copy_from_slice(&frame.id.to_be_bytes());
    out[HEADERS..HEADERS + payload.len()].copy_from_slice(payload);
    ENCAPSULATION + NTSCF + message
}

/// Read one packet of `stream`: its encapsulation number and its frame.
pub fn decode(stream: u64, packet: &[u8]) -> Result<(u32, Frame), Rejected> {
    use Rejected::Malformed;
    let Some((head, body)) = packet.split_first_chunk::<HEADERS>() else {
        return Err(Malformed("size"));
    };
    let word = |at: usize| u32::from_be_bytes([head[at], head[at + 1], head[at + 2], head[at + 3]]);
    if head[4] != SUBTYPE_NTSCF {
        return Err(Malformed("subtype"));
    }
    if head[5] & 0xF8 != STREAM_VALID_V0 {
        return Err(Malformed("version"));
    }
    if (u64::from(word(8)) << 32 | u64::from(word(12))) != stream {
        return Err(Rejected::OtherStream);
    }
    let message = ACF_CAN + body.len();
    if usize::from(head[5] & 0x07) << 8 | usize::from(head[6]) != message {
        return Err(Malformed("data length"));
    }
    if head[16] >> 1 != TYPE_CAN {
        return Err(Malformed("message type"));
    }
    if (usize::from(head[16] & 1) << 8 | usize::from(head[17])) * 4 != message {
        return Err(Malformed("message length"));
    }
    let flags = head[18];
    let len = body
        .len()
        .checked_sub(usize::from(flags >> 6))
        .ok_or(Malformed("padding"))?;
    let format = match (flags & FDF != 0, flags & BRS != 0, flags & ESI != 0) {
        (true, brs, esi) => Format::Fd { brs, esi },
        (false, false, false) => Format::Classic,
        (false, ..) => return Err(Malformed("flags")),
    };
    let _ = flags & MTV_BIT; // The timestamp is ignored, valid or not.
    // Three reserved bits sit above the 29 of the id.
    Frame::new(
        word(28) & 0x1FFF_FFFF,
        flags & EFF != 0,
        flags & RTR != 0,
        format,
        &body[..len],
    )
    .map(|frame| (word(0), frame))
    .ok_or(Malformed("CAN id, length or flags"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const STREAM: u64 = 0xaabb_ccdd_eeff_0001;

    fn hex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
            .collect()
    }

    fn fd(brs: bool, esi: bool) -> Format {
        Format::Fd { brs, esi }
    }

    /// Packets sent by Open1722 at commit `b695f712`, with the frame each one carries.
    fn captured() -> Vec<(u32, Vec<u8>, Frame)> {
        let classic = Format::Classic;
        let f = |id, ext, format, data: &[u8]| Frame::new(id, ext, false, format, data).unwrap();
        let eight = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
        vec![
            (
                0,
                hex(
                    "0000000082801800aabbccddeeff00010206200018f11f602acc92f1000001231122334455667788",
                ),
                f(0x123, false, classic, &eight),
            ),
            (
                2,
                hex("0000000282801402aabbccddeeff00010205e80018f11f6063f0be5c1abcdef0cc000000"),
                f(0x1abc_def0, true, classic, &[0xcc]),
            ),
            (
                1,
                hex(&format!(
                    "0000000182805001aabbccddeeff00010214260018f11f3b305b118800000123{}",
                    "ab".repeat(64)
                )),
                f(0x123, false, fd(true, false), &[0xab; 64]),
            ),
            (
                2,
                hex("0000000282801402aabbccddeeff00010205630018f11f3b39dad49000000123aabbcc00"),
                f(0x123, false, fd(false, true), &[0xaa, 0xbb, 0xcc]),
            ),
            (
                3,
                hex("0000000382801003aabbccddeeff00010204220018f11f3b435e778700000123"),
                f(0x123, false, fd(false, false), &[]),
            ),
            (
                7,
                hex(&format!(
                    "0000000782801c07aabbccddeeff000102072e0018f11f3b6972a6761abcdef0{}",
                    "cd".repeat(12)
                )),
                f(0x1abc_def0, true, fd(true, false), &[0xcd; 12]),
            ),
        ]
    }

    #[test]
    fn packets_from_open1722_decode() {
        for (sequence, packet, frame) in captured() {
            assert_eq!(decode(STREAM, &packet), Ok((sequence, frame)));
        }
    }

    /// Byte for byte the same packet, but for the timestamp, which is sent as zero and not valid.
    #[test]
    fn encoding_matches_open1722_but_for_the_timestamp() {
        for (sequence, mut packet, frame) in captured() {
            packet[18] &= !MTV_BIT;
            packet[20..28].fill(0);
            let mut out = [0xFF; MAX_PACKET];
            let size = encode(STREAM, sequence, &frame, &mut out);
            assert_eq!(out[..size], packet);
        }
    }

    /// Open1722 sends a standard-id remote frame this way with `--fd`; no CAN FD remote frame
    /// exists.
    #[test]
    fn a_remote_frame_marked_fd_is_malformed() {
        let packet = hex("0000000882801008aabbccddeeff00010204320018f11f3b72fa9d7300000123");
        assert!(matches!(
            decode(STREAM, &packet),
            Err(Rejected::Malformed(_))
        ));
    }

    #[test]
    fn each_wrong_field_is_refused() {
        let frame = Frame::new(0x123, false, false, fd(true, false), &[1, 2, 3]).unwrap();
        let mut out = [0; MAX_PACKET];
        let size = encode(STREAM, 9, &frame, &mut out);
        let good = out[..size].to_vec();
        assert_eq!(decode(STREAM, &good), Ok((9, frame)));
        assert_eq!(decode(STREAM + 1, &good), Err(Rejected::OtherStream));
        let changed = |at: usize, to: u8| {
            let mut bad = good.clone();
            bad[at] = to;
            decode(STREAM, &bad)
        };
        for (at, to, what) in [
            (4, 0x05, "subtype"),
            (5, 0x00, "version"), // stream id not valid
            (5, 0x90, "version"), // version 1
            (6, good[6] + 4, "data length"),
            (6, 0, "data length"),
            (16, 0x04, "message type"), // the brief CAN type
            (17, good[17] + 1, "message length"),
            (17, 0, "message length"),
            (18, good[18] & !FDF, "flags"), // bit-rate switch on a classic frame
        ] {
            assert_eq!(changed(at, to), Err(Rejected::Malformed(what)), "byte {at}");
        }
        // A standard id above 11 bits.
        assert!(changed(30, 0x08).is_err());
        assert!(decode(STREAM, &[good.clone(), vec![0; 4]].concat()).is_err());
    }

    /// No input panics: every truncation, and every value of every byte, of every captured packet.
    #[test]
    fn damaged_packets_never_panic() {
        for (_, packet, _) in captured() {
            for end in 0..packet.len() {
                assert!(decode(STREAM, &packet[..end]).is_err(), "cut to {end}");
            }
            for at in 0..packet.len() {
                for value in 0..=u8::MAX {
                    let mut bad = packet.clone();
                    bad[at] = value;
                    let _ = decode(STREAM, &bad);
                }
            }
        }
    }
}
