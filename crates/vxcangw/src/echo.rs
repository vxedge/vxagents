//! `vxcangw echo`: the test ECU. It answers each request frame with a reply frame that carries
//! the same payload, cut or zero-padded to the reply's length.

use crate::frame::{FD_SIZE, Format, Frame, MAX_DATA};
use crate::route::{Route, RouteError, Routes, Verdict};
use crate::socket::{Accept, Sender, lost_interface, wait_receiver};

/// The reply to `request`. A CAN FD reply switches bit rate if the request did.
fn reply_to(request: &Frame, reply: &Route) -> Option<Frame> {
    let mut data = [0; MAX_DATA];
    let payload = request.payload();
    data[..payload.len()].copy_from_slice(payload);
    let brs = matches!(request.format, Format::Fd { brs: true, .. });
    let format = if reply.fd {
        Format::Fd { brs, esi: false }
    } else {
        Format::Classic
    };
    let length = usize::from(reply.length);
    Frame::new(reply.id, reply.extended, false, format, &data[..length])
}

/// Answer until the process ends. Both messages are checked before it starts.
pub fn run(interface: &str, request: &Route, reply: &Route) -> Result<(), RouteError> {
    Routes::new(&[request.clone(), reply.clone()])?;
    let wanted = Routes::new(std::slice::from_ref(request))?;
    let accept = Accept::Only(wanted.ids().collect());
    let mut answers = Sender::new(interface);
    let mut raw = [0; FD_SIZE];
    let mut bus = wait_receiver(interface, &accept);
    loop {
        match bus.receive(&mut raw) {
            Ok(received) => {
                let frame = Frame::from_socket(&raw[..received.size]);
                let answer = frame
                    .filter(|f| wanted.judge(f) == Verdict::Pass)
                    .and_then(|f| reply_to(&f, reply));
                if let Some(answer) = answer
                    && let Err(e) = answers.send(&answer)
                {
                    tracing::warn!(interface, error = %e, "an answer was not sent");
                }
            }
            Err(e) => {
                if !lost_interface(&e) {
                    tracing::warn!(interface, error = %e, "cannot read the CAN bus");
                    std::thread::sleep(crate::socket::REOPEN_INTERVAL);
                }
                bus = wait_receiver(interface, &accept);
                tracing::info!(interface, "CAN interface is back");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reply_carries_the_requests_payload() {
        let brs = Format::Fd {
            brs: true,
            esi: true,
        };
        let request = Frame::new(0x100, false, false, brs, &[7; 16]).unwrap();
        let reply = |text: &str| reply_to(&request, &text.parse().unwrap()).unwrap();
        let same = reply("S=0x101:std:fd:16");
        assert_eq!((same.id, same.payload()), (0x101, &[7u8; 16][..]));
        assert_eq!(
            same.format,
            Format::Fd {
                brs: true,
                esi: false
            }
        );
        let longer = reply("S=0x101:ext:fd:20");
        assert!(longer.extended);
        assert_eq!(longer.payload()[14..], [7, 7, 0, 0, 0, 0]);
        assert_eq!(reply("S=1:std:classic:8").payload(), [7; 8]);
    }
}
