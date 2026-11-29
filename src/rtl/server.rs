//! The server's side of an `rtl_tcp` conversation: what is read from the
//! client's socket, what it is greeted with, what becomes of its
//! commands, and its samples.
//!
//! [`crate::Server`] finds out which protocol a client speaks and owns
//! what both share — the sockets, who controls, the radio. This is what
//! is `rtl_tcp`'s alone.

use std::io::Read;
use std::vec::Vec;

use crate::radio::{Iq, Radio};
use crate::rtl::{self, Command, Header};
use crate::sdr::{Challenge, Format};
use crate::server::Verdict;

/// Whether a byte can open an `rtl_tcp` client's first command: an
/// opcode the protocol has. Anything else on a new connection is some
/// other protocol's opening (an HTTP request, a TLS handshake), whose
/// bytes would go on to be read as commands.
pub(crate) fn opens(byte: u8) -> bool {
    !matches!(Command::parse([byte, 0, 0, 0, 0]), Command::Unknown { .. })
}

/// The client's commands, five bytes each, to `heard` until the socket
/// closes or `heard` says to stop. `leading` is what was read of the
/// first while the client's protocol was found out. The first command
/// must be one the protocol has ([`opens`]); after it, ones it has not
/// are passed on (and refused), as `rtl_tcp` passes over them.
pub(crate) fn read(conn: &mut impl Read, leading: &[u8], mut heard: impl FnMut(Command) -> bool) {
    let mut b = [0u8; Command::LEN];
    b[..leading.len()].copy_from_slice(leading);
    let mut have = leading.len();
    let mut first = true;
    while conn.read_exact(&mut b[have..]).is_ok() {
        have = 0;
        if core::mem::take(&mut first) && !opens(b[0]) {
            break;
        }
        if !heard(Command::parse(b)) {
            break;
        }
    }
}

/// What the client is sent first: the header, and a challenge after it
/// if the server holds keys.
pub(crate) fn greeting(radio: &impl Radio, challenge: Option<&Challenge>) -> Vec<u8> {
    let header = Header {
        tuner: radio.tuner(),
        gain_count: radio.gains_db().len() as u32,
    };
    let mut greeting = header.to_bytes().to_vec();
    if let Some(challenge) = challenge {
        greeting.extend_from_slice(&rtl::challenge_bytes(challenge));
    }
    greeting
}

/// Samples as the client takes them: 8 bits, unsigned, nothing around
/// them.
pub(crate) fn samples(samples: &[Iq]) -> Vec<u8> {
    let mut bytes = Vec::new();
    Format::Cu8.encode(samples, &mut bytes);
    bytes
}

/// One client's conversation.
#[derive(Default)]
pub(crate) struct Talk {
    /// A signature, as far as its [`Command::Proof`]s have brought it.
    proof: Vec<u8>,
    /// The commands for the radio since [`Talk::put`] last saw to them.
    pending: Vec<Command>,
}

impl Talk {
    /// One command from the client. A signature, once its last four
    /// bytes have come; anything else is kept for the radio.
    pub(crate) fn hear(&mut self, command: Command) -> Option<[u8; 64]> {
        let Command::Proof(bytes) = command else {
            self.pending.push(command);
            return None;
        };
        self.proof.extend_from_slice(&bytes);
        let signature = self.proof.as_slice().try_into().ok()?;
        self.proof.clear();
        Some(signature)
    }

    /// The commands kept, to the radio if the client controls it: each
    /// with what became of it. A burst of one setting (a dial being
    /// turned) is worth only its last word, and the rest are passed over
    /// unsaid; an `rtl_tcp` client is told nothing either way.
    pub(crate) fn put<R: Radio>(
        &mut self,
        radio: &mut R,
        controls: bool,
    ) -> Vec<(Command, Verdict)> {
        let pending = core::mem::take(&mut self.pending);
        let mut done = Vec::new();
        for (i, &command) in pending.iter().enumerate() {
            if !controls {
                done.push((command, Verdict::NotInControl));
            } else if !pending[i + 1..].iter().any(|c| c.slot() == command.slot()) {
                let verdict = match rtl::apply(radio, command) {
                    Ok(()) => Verdict::Done,
                    Err(e) => Verdict::Refused(e),
                };
                done.push((command, verdict));
            }
        }
        done
    }
}
