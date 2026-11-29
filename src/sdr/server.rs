//! The server's side of an `SDR0` conversation: what is read from the
//! client's socket, what it is greeted with, what becomes of its
//! requests, what it is told, and its samples.
//!
//! [`crate::Server`] finds out which protocol a client speaks and owns
//! what both share — the sockets, who controls, the radio. This is what
//! is `SDR0`'s alone.

use std::io::Read;
use std::string::ToString;
use std::vec;
use std::vec::Vec;

use crate::radio::{Iq, Radio};
use crate::sdr::{self, Ask, Challenge, Format, Message, Request, Status};
use crate::server::Verdict;

/// The client's requests to `heard` until the socket closes, `heard`
/// says to stop, or a frame is longer than any request. A frame of a
/// kind not known is passed over.
pub(crate) fn read(conn: &mut impl Read, mut heard: impl FnMut(Request) -> bool) {
    let mut header = [0u8; sdr::FRAME_HEADER];
    let mut payload = vec![0u8; sdr::MAX_REQUEST];
    while conn.read_exact(&mut header).is_ok() {
        let (kind, len) = sdr::frame_header(header);
        if len > sdr::MAX_REQUEST || conn.read_exact(&mut payload[..len]).is_err() {
            break;
        }
        if let Some(request) = Request::parse(kind, &payload[..len])
            && !heard(request)
        {
            break;
        }
    }
}

/// How the radio is set, for every client after a change.
pub(crate) fn state(radio: &impl Radio) -> Vec<u8> {
    Message::State(radio.state()).to_bytes()
}

/// A frame of samples, numbered by its first.
pub(crate) fn samples(index: u64, format: Format, samples: &[Iq]) -> Vec<u8> {
    sdr::samples_frame(index, format, samples)
}

fn reply(id: u32, status: Status, message: &str) -> Vec<u8> {
    Message::Reply {
        id,
        status,
        message: message.to_string(),
    }
    .to_bytes()
}

/// The answer to a proof: whether a key held here signed so, or `None`
/// if there was no challenge left to answer.
pub(crate) fn judged(id: u32, proven: Option<bool>) -> Vec<u8> {
    match proven {
        Some(true) => reply(id, Status::Done, ""),
        Some(false) => reply(id, Status::Refused, "the proof matches no key held here"),
        None => reply(
            id,
            Status::Refused,
            "no challenge to answer: none was sent, or it has been tried",
        ),
    }
}

/// What one request was.
pub(crate) enum Heard {
    /// Of the radio: kept for [`Talk::put`].
    Kept,
    /// A proof, for the server to judge and answer ([`judged`]).
    Proof { id: u32, signature: [u8; 64] },
    /// Of this conversation, and done: the reply to send.
    Done { ask: Ask, reply: Vec<u8> },
}

/// One client's conversation.
pub(crate) struct Talk {
    /// It has asked for samples.
    streaming: bool,
    /// The format of its samples.
    format: Format,
    /// The standing it was last told: its points, and whether it
    /// controls.
    told: Option<(u8, bool)>,
    /// The requests of the radio since [`Talk::put`] last saw to them.
    pending: Vec<Request>,
}

impl Talk {
    /// A conversation, and what the client is sent first: the magic,
    /// what the radio is, how it is set, and a challenge if the server
    /// holds keys. (Its standing follows: [`Talk::standing`].)
    pub(crate) fn open(radio: &impl Radio, challenge: Option<&Challenge>) -> (Talk, Vec<u8>) {
        let info = radio.info();
        let talk = Talk {
            streaming: false,
            format: Format::native(info.native_bits),
            told: None,
            pending: Vec::new(),
        };
        let mut greeting = sdr::MAGIC.to_vec();
        greeting.extend(Message::Radio(info).to_bytes());
        greeting.extend(state(radio));
        if let Some(&challenge) = challenge {
            greeting.extend(Message::Challenge(challenge).to_bytes());
        }
        (talk, greeting)
    }

    pub(crate) fn streaming(&self) -> bool {
        self.streaming
    }

    pub(crate) fn format(&self) -> Format {
        self.format
    }

    /// One request from the client.
    pub(crate) fn hear(&mut self, request: Request) -> Heard {
        let Request { id, ask } = request;
        match ask {
            Ask::Prove(signature) => return Heard::Proof { id, signature },
            Ask::Stream(on) => self.streaming = on,
            Ask::Format(format) => self.format = format,
            _ => {
                self.pending.push(request);
                return Heard::Kept;
            }
        }
        Heard::Done {
            ask,
            reply: reply(id, Status::Done, ""),
        }
    }

    /// The client's standing, as a frame if it is not what it was last
    /// told.
    pub(crate) fn standing(&mut self, points: u8, controls: bool) -> Option<Vec<u8>> {
        (self.told != Some((points, controls))).then(|| {
            self.told = Some((points, controls));
            Message::Control { points, controls }.to_bytes()
        })
    }

    /// The requests kept, to the radio if the client controls it: each
    /// with what became of it, and the replies that say so to the
    /// client.
    pub(crate) fn put<R: Radio>(
        &mut self,
        radio: &mut R,
        controls: bool,
    ) -> (Vec<(Ask, Verdict)>, Vec<u8>) {
        let (mut done, mut replies) = (Vec::new(), Vec::new());
        for Request { id, ask } in self.pending.drain(..) {
            let verdict = if !controls {
                replies.extend(reply(id, Status::NotInControl, ""));
                Verdict::NotInControl
            } else {
                match sdr::apply(radio, &ask) {
                    Ok(()) => {
                        replies.extend(reply(id, Status::Done, ""));
                        Verdict::Done
                    }
                    Err(e) => {
                        replies.extend(reply(id, Status::Refused, &e.to_string()));
                        Verdict::Refused(e)
                    }
                }
            };
            done.push((ask, verdict));
        }
        (done, replies)
    }
}
