//! The gateway of a vxedge CAN FD zone bus (`kind: can`), with the test ECU and the probe that
//! measure a round trip through it.
//!
//! A bus here is a Linux `vxcan` pair: frames, ids and flags are real, and bit timing,
//! arbitration, bus load and electrical faults do not exist.
//!
//! Cost: three threads that block on their sockets, fixed buffers, and no allocation per frame.

pub mod acf;
pub mod echo;
pub mod frame;
pub mod gateway;
pub mod probe;
pub mod route;
pub mod socket;
