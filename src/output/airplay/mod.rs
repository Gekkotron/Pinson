//! AirPlay 1 and 2 output: packets, crypto, resampling, RTSP, pairing and the sender.

pub mod ap2;
pub mod packet;
pub mod resample;
pub mod rtsp;
pub mod secure;
pub mod sink;
pub mod srp;
pub mod tlv8;

#[cfg(test)]
pub(crate) mod fake;

#[cfg(test)]
pub(crate) mod fake2;
