//! A network server for the sdr-* radio drivers, in two protocols on one
//! port.
//!
//! `rtl_tcp` is the de-facto network protocol for an RTL-SDR: a 12-byte
//! header, then unsigned 8-bit I/Q for as long as the client stays, with
//! 5-byte commands coming the other way ([`rtl`]). Any radio is served
//! in it, as an RTL-SDR. `SDR0` ([`sdr`]) is for a client that
//! would rather know what it is talking to: frames each way, the radio
//! described, every request answered, samples at the radio's own width.
//! A client's first four bytes say which.
//!
//! `no_std` (with `alloc`) at its core — what a server on any network
//! stack is made of:
//!
//! - [`rtl`] and [`sdr`]: each protocol's messages, to and from their
//!   bytes, and what puts one to a radio ([`rtl::apply`],
//!   [`sdr::apply`]). `rtl` is the side kept for what already speaks it;
//!   `sdr` is the one that grows.
//! - [`Radio`]: what a server needs of a radio — tune, set a rate and a
//!   gain, say what it is and how it is set, hand out samples.
//! The default `std` feature adds what needs sockets and threads:
//!
//! - [`Server`], generic over [`Radio`]: any number of clients hear the
//!   radio, one of them controls it — the longest connected, or, once
//!   any [`Authority`] is set (a Unix socket, trusted addresses, with
//!   `auth` Ed25519 keys), the one with the most of it and no other.
//!
//! `rtl` and `hackrf` (default) and `uhd` add the radios, and with them
//! the `sdr_net` command:
//!
//! - [`DriverRadio`], the [`Radio`] over `sdr-driver`: an RTL-SDR
//!   (sdr-rtl), a HackRF (sdr-hackrf) or a USRP B2xx (sdr-uhd), whichever
//!   the build has and the spec opens.
//!
#![cfg_attr(feature = "driver", doc = "```no_run")]
#![cfg_attr(not(feature = "driver"), doc = "```ignore")]
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! use sdr_net::{DriverRadio, Server};
//!
//! let radio = DriverRadio::open("")?; // the first radio found
//! let mut server = Server::bind(radio, "127.0.0.1:1234")?;
//! // Until the radio or the listener fails.
//! let why = server.run(&mut |event| eprintln!("{event:?}"));
//! Err(why.into())
//! # }
//! ```
//!
//! What an `rtl_tcp` client cannot be told: that protocol has no reply
//! channel, so a command the radio refuses (a rate outside its range, an
//! AGC it does not have) is reported here ([`Event::Refused`]) and the
//! stream carries on as it was. An `SDR0` client has its answer.

#![no_std]

extern crate alloc;
#[cfg(feature = "std")]
extern crate std;

#[cfg(feature = "auth")]
pub mod auth;
#[cfg(feature = "driver")]
mod driver;
mod radio;
pub mod rtl;
pub mod sdr;
#[cfg(feature = "std")]
mod server;

#[cfg(feature = "driver")]
pub use driver::DriverRadio;
pub use radio::{Info, Iq, Kind, Radio, Stage, StageInfo, State, Stopped};
pub use rtl::{Command, Header, Tuner};
#[cfg(feature = "std")]
pub use server::{Asked, Authority, Event, Peer, Protocol, ServeError, Server, Session};

pub use sdr_core::{Error, Result};
