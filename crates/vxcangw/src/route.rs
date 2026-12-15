//! Routes: the messages that may cross, and nothing else.

use std::collections::HashMap;
use std::str::FromStr;

use crate::frame::{Frame, STANDARD_MAX, is_length};

/// One message: `<name>=<id>:<std|ext>:<classic|fd>:<length>`, such as
/// `WindowCommand=0x100:std:fd:64`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    pub name: String,
    pub id: u32,
    pub extended: bool,
    pub fd: bool,
    pub length: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RouteError {
    #[error("`{0}` is not `<name>=<id>:<std|ext>:<classic|fd>:<length>`")]
    Syntax(String),
    #[error("route `{0}`: no such CAN frame: check its id and length")]
    Impossible(String),
    #[error("routes `{0}` and `{1}` have the same id")]
    SameId(String, String),
}

impl FromStr for Route {
    type Err = RouteError;

    fn from_str(text: &str) -> Result<Self, RouteError> {
        let parse = || {
            let (name, rest) = text.split_once('=')?;
            let mut fields = rest.split(':');
            let id = fields.next()?;
            let id = match id.strip_prefix("0x") {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => id.parse().ok()?,
            };
            let extended = choice(fields.next()?, "std", "ext")?;
            let fd = choice(fields.next()?, "classic", "fd")?;
            let length = fields.next()?.parse().ok()?;
            (!name.is_empty() && fields.next().is_none()).then(|| Route {
                name: name.to_string(),
                id,
                extended,
                fd,
                length,
            })
        };
        let route = parse().ok_or_else(|| RouteError::Syntax(text.to_string()))?;
        let id_max = if route.extended {
            0x1FFF_FFFF
        } else {
            STANDARD_MAX
        };
        if route.id > id_max || !is_length(route.fd, usize::from(route.length)) {
            return Err(RouteError::Impossible(route.name));
        }
        Ok(route)
    }
}

fn choice(text: &str, no: &str, yes: &str) -> Option<bool> {
    (text == yes || text == no).then_some(text == yes)
}

/// What a route table says about a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    /// No route names its id.
    NotRouted,
    /// Its id is routed, and its format or length is not the message's.
    Mismatch,
    /// A remote-transmission request: it carries no data to route.
    Remote,
}

/// The messages that may cross in one direction. Empty lets nothing cross.
#[derive(Debug, Clone, Default)]
pub struct Routes(HashMap<(u32, bool), Route>);

impl Routes {
    pub fn new(routes: &[Route]) -> Result<Self, RouteError> {
        let mut table = HashMap::new();
        for route in routes {
            if let Some(first) = table.insert((route.id, route.extended), route.clone()) {
                return Err(RouteError::SameId(first.name, route.name.clone()));
            }
        }
        Ok(Self(table))
    }

    pub fn judge(&self, frame: &Frame) -> Verdict {
        match self.0.get(&(frame.id, frame.extended)) {
            None => Verdict::NotRouted,
            Some(_) if frame.remote => Verdict::Remote,
            Some(r) if r.fd != frame.is_fd() || usize::from(r.length) != frame.payload().len() => {
                Verdict::Mismatch
            }
            Some(_) => Verdict::Pass,
        }
    }

    /// Each routed id, with whether it is extended.
    pub fn ids(&self) -> impl Iterator<Item = (u32, bool)> + '_ {
        self.0.keys().copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::Format;

    const FD: Format = Format::Fd {
        brs: false,
        esi: false,
    };

    #[test]
    fn routes_parse() {
        let r: Route = "WindowCommand=0x100:std:fd:64".parse().unwrap();
        assert_eq!((r.id, r.extended, r.fd, r.length), (0x100, false, true, 64));
        let r: Route = "X=256:ext:classic:8".parse().unwrap();
        assert_eq!((r.id, r.extended, r.fd, r.length), (256, true, false, 8));
        for bad in [
            "",
            "=0x1:std:fd:8",
            "X=0x1:std:fd",
            "X=0x1:std:fd:8:9",
            "X=0x1:11:fd:8",
            "X=0xZZ:std:fd:8",
        ] {
            assert!(
                matches!(bad.parse::<Route>(), Err(RouteError::Syntax(_))),
                "{bad}"
            );
        }
        for bad in ["X=0x800:std:fd:8", "X=1:std:fd:9", "X=1:std:classic:12"] {
            assert!(
                matches!(bad.parse::<Route>(), Err(RouteError::Impossible(_))),
                "{bad}"
            );
        }
    }

    #[test]
    fn only_a_listed_frame_passes() {
        let routes = Routes::new(&["A=0x100:std:fd:8".parse().unwrap()]).unwrap();
        let judge = |id, ext, remote, format, data: &[u8]| {
            routes.judge(&Frame::new(id, ext, remote, format, data).unwrap())
        };
        assert_eq!(judge(0x100, false, false, FD, &[0; 8]), Verdict::Pass);
        assert_eq!(judge(0x101, false, false, FD, &[0; 8]), Verdict::NotRouted);
        // The same number as an extended id is another id.
        assert_eq!(judge(0x100, true, false, FD, &[0; 8]), Verdict::NotRouted);
        assert_eq!(judge(0x100, false, false, FD, &[0; 7]), Verdict::Mismatch);
        assert_eq!(
            judge(0x100, false, false, Format::Classic, &[0; 8]),
            Verdict::Mismatch
        );
        assert_eq!(
            judge(0x100, false, true, Format::Classic, &[]),
            Verdict::Remote
        );
        let nothing = Frame::new(0x100, false, false, FD, &[0; 8]).unwrap();
        assert_eq!(Routes::default().judge(&nothing), Verdict::NotRouted);
    }

    #[test]
    fn one_id_in_two_routes_is_refused() {
        let pair = ["A=1:std:fd:8", "B=1:std:fd:16"].map(|r| r.parse().unwrap());
        assert!(matches!(Routes::new(&pair), Err(RouteError::SameId(..))));
    }
}
