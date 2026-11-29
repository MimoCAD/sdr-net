//! The server: any number of clients hear the radio, one of them
//! controls it, and each is spoken to in the protocol it opened with:
//! `rtl_tcp` ([`crate::rtl`]) or `SDR0` ([`crate::sdr`]).
//!
//! What is here is what the two share: the listeners and the sockets,
//! which protocol a client speaks, who has authority and who controls,
//! and the radio, read once for everyone. What is one protocol's alone —
//! how its client is read, greeted, answered and sent samples — is that
//! protocol's `server` module.
//!
//! The radio stays on the caller's thread; each client has two of its
//! own, one for each direction of its socket, and a queue between the
//! radio and its socket — so a client that reads slowly loses samples of
//! its own and holds up neither the radio nor anyone else.

use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use std::vec;
use std::vec::Vec;

use crate::radio::{Iq, Radio, Stopped};
use crate::rtl::{self, Command};
use crate::sdr::{self, Ask, Challenge, Format, Request};
use crate::{Error, Result};

/// The size of one read from the radio, samples.
const CHUNK_SAMPLES: usize = 32 * 1024;

/// Samples waiting for one client's socket before new ones are dropped
/// for it: 16 MiB, 4 s of a 2.048 Msps stream at 8 bits. Clients that
/// fall behind together queue the same bytes once; the most all of them
/// can hold is this for each.
const QUEUE_BYTES: usize = 16 << 20;

/// What may wait for a client's socket beyond its samples — replies,
/// states — before it is let go of as a client that does not read.
const REPLY_ROOM: usize = 1 << 20;

/// How many requests a client may have seen to at once, and how fast
/// that allowance comes back. A burst (the settings a client sends on
/// connecting, a dial being turned) goes through whole; past it a client
/// is read from at this rate and no faster, the rest waiting in its own
/// socket. So one client's requests cost the radio and the others a
/// bounded amount of time, however many it sends.
const REQUEST_BURST: usize = 64;
const REQUESTS_PER_SEC: f64 = 200.0;

/// The most clients at once unless set ([`Server::max_clients`]): each
/// is two threads, three sockets and up to [`QUEUE_BYTES`] of samples.
const MAX_CLIENTS: usize = 32;

/// How many of those places are kept for clients with authority.
const RESERVED: usize = 3;

/// A client that has neither asked anything nor taken a byte for this
/// long gives its place to a new one when there is no other.
const IDLE_EVICT: Duration = Duration::from_secs(10);

/// How long a client let into a kept place has to prove a key.
const PROVE_WAIT: Duration = Duration::from_secs(3);

/// How long a listener's first commands are waited for before the radio
/// starts: a client sets its frequency, rate and gain on connecting, and
/// an idle radio takes them at once where a streaming one pauses or
/// restarts for each.
const SETTLE: Duration = Duration::from_millis(50);

/// How long a new client's hello is waited for before it is taken for
/// an `rtl_tcp` client, which may say nothing first
/// ([`Server::hello_wait`]).
const HELLO_WAIT: Duration = Duration::from_millis(200);

/// How often the listeners are asked for a client while there is none.
const IDLE_POLL: Duration = Duration::from_millis(20);

/// A connected client: its number (counted from 1 as clients arrive) and
/// where it came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Peer {
    pub id: u64,
    /// The client's address; `None` over the Unix socket.
    pub addr: Option<SocketAddr>,
}

impl core::fmt::Display for Peer {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.addr {
            Some(addr) => write!(f, "#{} {addr}", self.id),
            None => write!(f, "#{} (unix socket)", self.id),
        }
    }
}

/// The protocol a client opened with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    /// `rtl_tcp`: it sent no hello.
    RtlTcp,
    /// `SDR0`: it sent a hello, `SDR` and a version.
    Sdr0,
}

/// What a client asked, in its protocol.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Asked {
    Rtl(Command),
    Sdr(Ask),
}

impl core::fmt::Display for Asked {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Asked::Rtl(command) => write!(f, "{command:?}"),
            Asked::Sdr(ask) => write!(f, "{ask:?}"),
        }
    }
}

/// What gives a client control of the radio, most first. Each thing a
/// client has shown counts for so much — a proven key 4, the Unix socket
/// 2, an address of [`Server::control_from`] 1 — and they add up
/// ([`Authority::points`]): the client with the most controls, taking
/// control from one with less the moment it has more, and between two
/// with the same the longer connected keeps it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Authority {
    /// Over the Unix socket, and proved a key: 6.
    UnixKey,
    /// From an address of [`Server::control_from`], and proved a key: 5.
    /// The radio's keeper, reaching it from where they are expected.
    AddressKey,
    /// Proved a key, from any other address: 4.
    Key,
    /// Over the Unix socket: 2.
    Unix,
    /// From an address of [`Server::control_from`]: 1.
    Address,
}

impl Authority {
    /// What it counts for: 4 for a key, 2 for the Unix socket, 1 for a
    /// trusted address, added.
    pub fn points(self) -> u8 {
        match self {
            Authority::UnixKey => 6,
            Authority::AddressKey => 5,
            Authority::Key => 4,
            Authority::Unix => 2,
            Authority::Address => 1,
        }
    }
}

impl core::fmt::Display for Authority {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Authority::UnixKey => "the Unix socket and a proven key",
            Authority::Key => "a proven key",
            Authority::Unix => "the Unix socket",
            Authority::AddressKey => "a trusted address and a proven key",
            Authority::Address => "a trusted address",
        })
    }
}

/// What happened, as it happens.
#[derive(Debug)]
pub enum Event {
    /// A client connected and its protocol is known, with the authority
    /// it has by how it came.
    Connected {
        peer: Peer,
        protocol: Protocol,
        authority: Option<Authority>,
    },
    /// A client proved a key of [`Server::authorized_keys`]: this is its
    /// authority from here.
    Authenticated(Peer, Authority),
    /// A client's proof matched no key the server holds. It stays as it
    /// was; a connection has one try.
    Unproven(Peer),
    /// This client's commands are the radio's from here.
    Controls(Peer),
    /// The client that controlled is gone and none of those left may:
    /// the radio stays as it is set.
    Uncontrolled,
    /// What a client asked, done: the controlling client's of the
    /// radio, or any client's of the server (its stream, its format).
    Applied(Peer, Asked),
    /// What the controlling client asked, refused by the radio; the
    /// stream carries on as it was.
    Refused(Peer, Asked, Error),
    /// What a client that does not control asked of the radio: dropped
    /// (an `SDR0` client is told so).
    Ignored(Peer, Asked),
    /// A connection was refused: the server is full, and it had no claim
    /// on anyone's place ([`Server::max_clients`]).
    TurnedAway(Option<SocketAddr>),
    /// A client was let go of to make room for another, or because it
    /// was given a place to prove a key in and did not.
    /// [`Event::Disconnected`] follows.
    Evicted(Peer),
    /// A client left.
    Disconnected(Peer, Session),
    /// The last client left and the radio stopped.
    Idle(Stopped),
}

/// One client's stay.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Session {
    /// Bytes of samples queued for the client.
    pub sent_bytes: u64,
    /// Bytes of samples dropped for this client because it read too
    /// slowly.
    pub dropped_bytes: u64,
}

/// Why the server stopped.
#[derive(Debug)]
pub enum ServeError {
    /// A listener failed.
    Accept(io::Error),
    /// The radio failed.
    Radio(Error),
}

impl core::fmt::Display for ServeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            ServeError::Accept(e) => write!(f, "accept failed: {e}"),
            ServeError::Radio(e) => write!(f, "radio failed: {e}"),
        }
    }
}

impl core::error::Error for ServeError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            ServeError::Accept(e) => Some(e),
            ServeError::Radio(e) => Some(e),
        }
    }
}

/// A client's socket, of either kind.
enum Conn {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixStream),
}

impl Conn {
    fn try_clone(&self) -> io::Result<Conn> {
        Ok(match self {
            Conn::Tcp(s) => Conn::Tcp(s.try_clone()?),
            #[cfg(unix)]
            Conn::Unix(s) => Conn::Unix(s.try_clone()?),
        })
    }

    /// As a client's threads want it. A socket accepted from a
    /// non-blocking listener is non-blocking itself on some systems.
    fn prepare(&self) -> io::Result<()> {
        match self {
            Conn::Tcp(s) => {
                let _ = s.set_nodelay(true);
                s.set_nonblocking(false)
            }
            #[cfg(unix)]
            Conn::Unix(s) => s.set_nonblocking(false),
        }
    }

    /// How long a read waits (`None`: until there is something).
    fn set_read_timeout(&self, wait: Option<Duration>) {
        let _ = match self {
            Conn::Tcp(s) => s.set_read_timeout(wait),
            #[cfg(unix)]
            Conn::Unix(s) => s.set_read_timeout(wait),
        };
    }

    fn shutdown(&self) {
        let _ = match self {
            Conn::Tcp(s) => s.shutdown(Shutdown::Both),
            #[cfg(unix)]
            Conn::Unix(s) => s.shutdown(Shutdown::Both),
        };
    }
}

impl Read for Conn {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Conn::Tcp(s) => s.read(buf),
            #[cfg(unix)]
            Conn::Unix(s) => s.read(buf),
        }
    }
}

impl Write for Conn {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Conn::Tcp(s) => s.write(buf),
            #[cfg(unix)]
            Conn::Unix(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The Unix socket: its listener, and its file to take away after.
#[cfg(unix)]
struct UnixEndpoint {
    listener: std::os::unix::net::UnixListener,
    path: std::path::PathBuf,
}

#[cfg(unix)]
impl UnixEndpoint {
    fn bind(path: &std::path::Path) -> io::Result<UnixEndpoint> {
        use std::os::unix::fs::FileTypeExt;
        use std::os::unix::net::{UnixListener, UnixStream};
        let listener = match UnixListener::bind(path) {
            // A socket nobody answers is one a server left behind.
            Err(e)
                if e.kind() == io::ErrorKind::AddrInUse
                    && std::fs::metadata(path)?.file_type().is_socket()
                    && UnixStream::connect(path)
                        .is_err_and(|e| e.kind() == io::ErrorKind::ConnectionRefused) =>
            {
                std::fs::remove_file(path)?;
                UnixListener::bind(path)?
            }
            other => other?,
        };
        listener.set_nonblocking(true)?;
        Ok(UnixEndpoint {
            listener,
            path: path.to_path_buf(),
        })
    }
}

#[cfg(unix)]
impl Drop for UnixEndpoint {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// A client as it arrives.
struct Arrival {
    conn: Conn,
    peer: Peer,
    /// From an address of [`Server::control_from`].
    trusted: bool,
}

/// What a client's socket brings.
enum Inbound {
    /// Its protocol, first.
    Hello(Protocol),
    Rtl(Command),
    Sdr(Request),
}

/// What became of something asked of the radio.
pub(crate) enum Verdict {
    Done,
    /// The radio would not.
    Refused(Error),
    /// The client does not control the radio.
    NotInControl,
}

/// A client's conversation, in its protocol.
enum Talk {
    Rtl(rtl::server::Talk),
    Sdr(sdr::server::Talk),
}

impl Talk {
    /// It gets samples: an `rtl_tcp` client always, an `SDR0` client
    /// once it asks.
    fn streaming(&self) -> bool {
        match self {
            Talk::Rtl(_) => true,
            Talk::Sdr(talk) => talk.streaming(),
        }
    }
}

/// A client's reading thread: its protocol by whether it opens with a
/// hello, then what it asks, until its socket closes.
///
/// A hello is four bytes: the name `SDR` and a version. A client that
/// sends one is an `SDR0` client whichever version it names (it is
/// answered with the one spoken here). A client that sends none — it
/// opens with anything else, or with nothing while it is waited for —
/// is an `rtl_tcp` client, and what it sent is the start of its first
/// command.
fn listen(mut conn: Conn, hello_wait: Duration, heard: SyncSender<Inbound>) {
    let mut first = [0u8; 4];
    let mut got = 0;
    let give_up = Instant::now() + hello_wait;
    let protocol = loop {
        let left = give_up.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break Protocol::RtlTcp;
        }
        conn.set_read_timeout(Some(left));
        match conn.read(&mut first[got..]) {
            Ok(0) => return,
            Ok(n) => {
                got += n;
                // The whole name, byte for byte as it comes; then any
                // version.
                let name = got.min(sdr::TAG.len());
                if first[..name] != sdr::TAG[..name] {
                    break Protocol::RtlTcp;
                }
                if got == first.len() {
                    break Protocol::Sdr0;
                }
            }
            Err(e) => match e.kind() {
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => break Protocol::RtlTcp,
                io::ErrorKind::Interrupted => {}
                _ => return,
            },
        }
    };
    conn.set_read_timeout(None);
    // What a client opens with, if it is no hello, is a command: one that
    // is no command of rtl_tcp's (an HTTP request, a TLS handshake) is no
    // client, and is not answered.
    if protocol == Protocol::RtlTcp && got > 0 && !rtl::server::opens(first[0]) {
        return;
    }
    if heard.send(Inbound::Hello(protocol)).is_err() {
        return;
    }
    match protocol {
        Protocol::RtlTcp => rtl::server::read(&mut conn, &first[..got], |command| {
            heard.send(Inbound::Rtl(command)).is_ok()
        }),
        Protocol::Sdr0 => sdr::server::read(&mut conn, |request| {
            heard.send(Inbound::Sdr(request)).is_ok()
        }),
    }
}

/// One connected client: its socket's two threads and what joins them to
/// the radio's.
struct Client {
    peer: Peer,
    conn: Conn,
    /// Bytes to its socket. Hung up once a write has failed.
    out: Sender<Arc<[u8]>>,
    /// The bytes sent to `out` and not yet written.
    backlog: Arc<AtomicUsize>,
    /// What its socket brings. Hung up once it has closed.
    heard: Receiver<Inbound>,
    threads: [JoinHandle<()>; 2],
    /// Its conversation, once its first bytes, or its silence, have
    /// said in which protocol.
    talk: Option<Talk>,
    /// From an address of [`Server::control_from`].
    trusted: bool,
    /// It answered its challenge with a key the server holds.
    proven: bool,
    /// What it was asked to sign, until it has tried.
    challenge: Option<Challenge>,
    /// Bytes its socket has taken, counted by its writing thread.
    wrote: Arc<AtomicU64>,
    /// That count when last looked at, and when it last moved or the
    /// client last asked anything: how long it has been idle.
    seen_wrote: u64,
    active: Instant,
    /// Requests it may still have seen to ([`REQUEST_BURST`]), as of
    /// `refilled`.
    allowance: f64,
    refilled: Instant,
    /// It holds a kept place, and must have authority by then.
    prove_by: Option<Instant>,
    gone: bool,
    session: Session,
}

impl Client {
    /// The client's threads around an accepted socket. `None` if the
    /// socket is already no use.
    fn admit(arrival: Arrival, hello_wait: Duration) -> Option<Client> {
        let Arrival {
            conn,
            peer,
            trusted,
        } = arrival;
        conn.prepare().ok()?;
        let (from_client, mut to_client) = (conn.try_clone().ok()?, conn.try_clone().ok()?);
        // Bounded: a client that asks faster than it is seen to waits in
        // its own socket.
        let (heard_tx, heard) = mpsc::sync_channel::<Inbound>(REQUEST_BURST);
        let (out, out_rx) = mpsc::channel::<Arc<[u8]>>();
        let backlog = Arc::new(AtomicUsize::new(0));
        let wrote = Arc::new(AtomicU64::new(0));
        // A thread the system will not give is a client not taken, not a
        // server brought down.
        let reader = thread::Builder::new()
            .spawn(move || listen(from_client, hello_wait, heard_tx))
            .ok()?;
        let (waiting, written) = (backlog.clone(), wrote.clone());
        let writer = thread::Builder::new().spawn(move || {
            for chunk in out_rx {
                if to_client.write_all(&chunk).is_err() {
                    break;
                }
                waiting.fetch_sub(chunk.len(), Ordering::Relaxed);
                written.fetch_add(chunk.len() as u64, Ordering::Relaxed);
            }
        });
        let Ok(writer) = writer else {
            conn.shutdown();
            let _ = reader.join();
            return None;
        };
        let now = Instant::now();
        Some(Client {
            peer,
            conn,
            out,
            backlog,
            heard,
            threads: [reader, writer],
            talk: None,
            trusted,
            proven: false,
            challenge: None,
            wrote,
            seen_wrote: 0,
            active: now,
            allowance: REQUEST_BURST as f64,
            refilled: now,
            prove_by: None,
            gone: false,
            session: Session::default(),
        })
    }

    /// How many requests it may have seen to now.
    fn may_ask(&mut self, now: Instant) -> usize {
        let back = now.duration_since(self.refilled).as_secs_f64() * REQUESTS_PER_SEC;
        self.allowance = (self.allowance + back).min(REQUEST_BURST as f64);
        self.refilled = now;
        self.allowance as usize
    }

    /// How long since it asked anything or took a byte.
    fn idle(&mut self, now: Instant) -> Duration {
        let wrote = self.wrote.load(Ordering::Relaxed);
        if wrote != self.seen_wrote {
            self.seen_wrote = wrote;
            self.active = now;
        }
        now.duration_since(self.active)
    }

    /// What the client has shown, as the authority it gives.
    fn authority(&self) -> Option<Authority> {
        let unix = self.peer.addr.is_none();
        match (unix, self.proven, self.trusted) {
            (true, true, _) => Some(Authority::UnixKey),
            (true, false, _) => Some(Authority::Unix),
            (false, true, false) => Some(Authority::Key),
            (false, true, true) => Some(Authority::AddressKey),
            (false, false, true) => Some(Authority::Address),
            (false, false, false) => None,
        }
    }

    fn points(&self) -> u8 {
        self.authority().map_or(0, Authority::points)
    }

    /// It is there, and wants samples.
    fn streaming(&self) -> bool {
        !self.gone && self.talk.as_ref().is_some_and(Talk::streaming)
    }

    /// Bytes that must reach the client (a greeting, a frame that is not
    /// samples): queued behind whatever samples wait — but a client that
    /// lets these too pile up is not reading, and is let go of.
    fn send(&mut self, bytes: impl Into<Arc<[u8]>>) {
        let bytes = bytes.into();
        let waiting = self.backlog.fetch_add(bytes.len(), Ordering::Relaxed) + bytes.len();
        self.gone |= self.out.send(bytes).is_err() || waiting > QUEUE_BYTES + REPLY_ROOM;
    }

    /// One read's samples to the client's queue, or counted as dropped
    /// when too much waits there already.
    fn offer(&mut self, chunk: &Arc<[u8]>) {
        if self.backlog.load(Ordering::Relaxed) + chunk.len() > QUEUE_BYTES {
            self.session.dropped_bytes += chunk.len() as u64;
            return;
        }
        self.session.sent_bytes += chunk.len() as u64;
        self.send(chunk.clone());
    }

    /// Hang up and wait for the threads.
    fn close(self) -> Session {
        // The writer may be blocked on a client that stopped reading; the
        // reader waits for a command, or for room to hand one over. Both
        // ends of both are let go of before either thread is waited for.
        drop((self.out, self.heard));
        self.conn.shutdown();
        for t in self.threads {
            let _ = t.join();
        }
        self.session
    }
}

/// A server for any number of clients at once, over any [`Radio`], in
/// two protocols on the one port: a client that opens with a hello
/// (`SDR` and a version) is spoken to in `SDR0` ([`crate::sdr`]); one
/// that sends none is an `rtl_tcp` client ([`crate::rtl`]).
///
/// All of them get the same samples; at most one controls the radio:
/// what it asks is done, what anyone else asks of the radio is dropped
/// ([`Event::Ignored`]; an `SDR0` client is told).
///
/// **With no authority set** — no [`Server::listen_unix`], no
/// [`Server::control_from`], no [`Server::authorized_keys`] — the client
/// connected longest controls: the first to come, and when it leaves the
/// next.
///
/// **With any of them set, only a client with [`Authority`] controls.**
/// The one with the most of it does; between equals, the one that came
/// last. So the client the radio belongs to can lose its connection and
/// have the radio back on returning, whoever came meanwhile — its own
/// lost connection included, which the server may go on believing in for
/// minutes. A client without authority only listens: alone, it hears the
/// radio as it was last set.
///
/// Setting any of the three is what restricts control, whatever is set:
/// an empty list of keys or of addresses is a server nobody but the Unix
/// socket's clients controls, not one anybody does.
///
/// **There is room for so many clients** ([`Server::max_clients`]), and
/// three of the places are kept for clients with authority, so that
/// filling the server does not keep its owner out. A newcomer without
/// authority finding the rest taken has the place of a client that has
/// been idle a while, if there is one; one with authority always has a
/// place, at the cost of the idlest client with no more authority than
/// it. A client that asks faster than a server can reasonably be asked
/// is read from more slowly, and one that does not read what it is sent
/// loses its samples and, past that, its connection.
///
/// The radio receives while a client wants samples — an `rtl_tcp` client
/// always does, an `SDR0` client says — and stops when none does, keeping
/// its settings.
pub struct Server<R> {
    radio: R,
    listener: TcpListener,
    #[cfg(unix)]
    unix: Option<UnixEndpoint>,
    control_from: Vec<IpAddr>,
    #[cfg(feature = "auth")]
    keys: Vec<crate::auth::PublicKey>,
    hello_wait: Duration,
    /// Control is only for clients with authority.
    restricted: bool,
    max_clients: usize,
    arrivals: u64,
    /// Samples read from the radio so far: the number of the next.
    read: u64,
}

impl<R: Radio> Server<R> {
    /// Listen on `addr` (`rtl_tcp`'s is `127.0.0.1:1234`).
    pub fn bind(radio: R, addr: impl ToSocketAddrs) -> io::Result<Server<R>> {
        Ok(Server::new(radio, TcpListener::bind(addr)?))
    }

    pub fn new(radio: R, listener: TcpListener) -> Server<R> {
        Server {
            radio,
            listener,
            #[cfg(unix)]
            unix: None,
            control_from: Vec::new(),
            #[cfg(feature = "auth")]
            keys: Vec::new(),
            hello_wait: HELLO_WAIT,
            restricted: false,
            max_clients: MAX_CLIENTS,
            arrivals: 0,
            read: 0,
        }
    }

    /// Listen on a Unix socket at `path` as well. Its clients have
    /// authority ([`Authority::Unix`]): only this machine reaches it, and
    /// of this machine only those its file's permissions let in. The file
    /// is made here (one a server left behind is replaced) and removed
    /// with the server.
    #[cfg(unix)]
    pub fn listen_unix(&mut self, path: impl AsRef<std::path::Path>) -> io::Result<()> {
        self.unix = Some(UnixEndpoint::bind(path.as_ref())?);
        self.restricted = true;
        Ok(())
    }

    /// The addresses whose TCP clients have authority
    /// ([`Authority::Address`]; none unless set). An address is no proof
    /// of who is at it: for a network, and machines, that are trusted.
    ///
    /// Calling this restricts control to clients with authority even if
    /// the list is empty.
    pub fn control_from(&mut self, addrs: impl IntoIterator<Item = IpAddr>) {
        self.control_from = addrs.into_iter().map(|a| a.to_canonical()).collect();
        self.restricted = true;
    }

    /// The keys whose holders have authority (none unless set). With any
    /// set, every client is sent a [`Challenge`]: an `rtl_tcp` client
    /// after the header, an `SDR0` client as a frame.
    ///
    /// Calling this restricts control to clients with authority even if
    /// the list is empty (a file of keys with no Ed25519 key in it is
    /// such a list): nobody proves a key that is not there.
    #[cfg(feature = "auth")]
    pub fn authorized_keys(&mut self, keys: Vec<crate::auth::PublicKey>) {
        self.keys = keys;
        self.restricted = true;
    }

    /// The most clients at once (32 unless set; at least 1). Three of
    /// the places — or all but one, if there are fewer than four — are
    /// kept for clients with authority.
    pub fn max_clients(&mut self, clients: usize) {
        self.max_clients = clients.max(1);
    }

    /// How long a new client's hello is waited for before it is taken
    /// for an `rtl_tcp` client (200 ms unless set). An `rtl_tcp` client
    /// that says nothing on connecting gets its header this much later;
    /// one that sends a command at once, at once.
    pub fn hello_wait(&mut self, wait: Duration) {
        self.hello_wait = wait.max(Duration::from_millis(1));
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    pub fn radio(&mut self) -> &mut R {
        &mut self.radio
    }

    pub fn into_radio(self) -> R {
        self.radio
    }

    /// The next client waiting on either listener, if one is.
    fn accept(&mut self) -> io::Result<Option<Arrival>> {
        // Nothing waiting, or a client that gave up while it waited.
        let nobody = |e: &io::Error| {
            matches!(
                e.kind(),
                io::ErrorKind::WouldBlock
                    | io::ErrorKind::Interrupted
                    | io::ErrorKind::ConnectionAborted
            )
        };
        let (conn, addr, trusted) = 'found: {
            match self.listener.accept() {
                Ok((sock, addr)) => {
                    let trusted = self.control_from.contains(&addr.ip().to_canonical());
                    break 'found (Conn::Tcp(sock), Some(addr), trusted);
                }
                Err(e) if nobody(&e) => {}
                Err(e) => return Err(e),
            }
            #[cfg(unix)]
            if let Some(unix) = &self.unix {
                match unix.listener.accept() {
                    Ok((sock, _)) => break 'found (Conn::Unix(sock), None, false),
                    Err(e) if nobody(&e) => {}
                    Err(e) => return Err(e),
                }
            }
            return Ok(None);
        };
        self.arrivals += 1;
        Ok(Some(Arrival {
            conn,
            peer: Peer {
                id: self.arrivals,
                addr,
            },
            trusted,
        }))
    }

    /// Whether the server holds a key a client could prove.
    fn holds_keys(&self) -> bool {
        #[cfg(feature = "auth")]
        return !self.keys.is_empty();
        #[cfg(not(feature = "auth"))]
        false
    }

    /// A challenge for a new client, if the server holds keys.
    fn challenge(&self) -> Option<Challenge> {
        #[cfg(feature = "auth")]
        if !self.keys.is_empty() {
            return crate::auth::challenge().ok();
        }
        None
    }

    /// Whether a key the server holds signed the challenge so.
    #[cfg_attr(not(feature = "auth"), allow(unused_variables))]
    fn proven(&self, challenge: &Challenge, signature: &[u8; 64]) -> bool {
        #[cfg(feature = "auth")]
        return self.keys.iter().any(|k| k.verifies(challenge, signature));
        #[cfg(not(feature = "auth"))]
        false
    }

    /// Wait for a client, then serve it and all who join it until the
    /// last has left and the radio has stopped: what the radio counted
    /// meanwhile.
    pub fn serve_until_idle(
        &mut self,
        on_event: &mut dyn FnMut(Event),
    ) -> core::result::Result<Stopped, ServeError> {
        // The listeners are asked, never waited in: there may be two,
        // and while serving there is the radio to read.
        self.listener
            .set_nonblocking(true)
            .map_err(ServeError::Accept)?;
        let first = loop {
            match self.accept().map_err(ServeError::Accept)? {
                Some(arrival) => break arrival,
                None => thread::sleep(IDLE_POLL),
            }
        };

        let mut clients = Vec::new();
        let mut counted = Stopped::default();
        let pumped = self.pump(first, &mut clients, &mut counted, on_event);
        for client in clients {
            let (peer, greeted) = (client.peer, client.talk.is_some());
            let session = client.close();
            if greeted {
                on_event(Event::Disconnected(peer, session));
            }
        }
        let stopped = self.radio.stop();
        pumped.map_err(ServeError::Radio)?;
        counted += stopped.map_err(ServeError::Radio)?;
        on_event(Event::Idle(counted));
        Ok(counted)
    }

    /// Serve until a listener or the radio fails.
    pub fn run(&mut self, on_event: &mut dyn FnMut(Event)) -> ServeError {
        loop {
            if let Err(e) = self.serve_until_idle(on_event) {
                return e;
            }
        }
    }

    /// A client's protocol is known: its conversation opens, with that
    /// protocol's greeting.
    fn greet(&self, client: &mut Client, protocol: Protocol, on_event: &mut dyn FnMut(Event)) {
        client.challenge = self.challenge();
        let challenge = client.challenge.as_ref();
        let (talk, greeting) = match protocol {
            Protocol::RtlTcp => (
                Talk::Rtl(rtl::server::Talk::default()),
                rtl::server::greeting(&self.radio, challenge),
            ),
            Protocol::Sdr0 => {
                let (talk, greeting) = sdr::server::Talk::open(&self.radio, challenge);
                (Talk::Sdr(talk), greeting)
            }
        };
        client.talk = Some(talk);
        client.send(greeting);
        on_event(Event::Connected {
            peer: client.peer,
            protocol,
            authority: client.authority(),
        });
    }

    /// A client has sent a signature: whether a key held here signed its
    /// challenge so. `None` if it has no challenge left (none was sent,
    /// or this is not its first try).
    fn judge(
        &self,
        client: &mut Client,
        signature: &[u8; 64],
        on_event: &mut dyn FnMut(Event),
    ) -> Option<bool> {
        let challenge = client.challenge.take()?;
        client.proven = self.proven(&challenge, signature);
        on_event(match client.authority() {
            Some(authority) if client.proven => Event::Authenticated(client.peer, authority),
            _ => Event::Unproven(client.peer),
        });
        Some(client.proven)
    }

    /// Everything the clients' sockets have brought, each to its
    /// conversation: a protocol is greeted, a proof judged, what is
    /// asked of the conversation done, and what is asked of the radio
    /// kept there for whoever controls it. With `settle`, the first
    /// client that wants samples is waited on for what it asks first.
    fn hear(&self, clients: &mut [Client], settle: bool, on_event: &mut dyn FnMut(Event)) {
        let mut wait = if settle { SETTLE } else { Duration::ZERO };
        let mut heard = Vec::new();
        for client in clients.iter_mut() {
            let patience = if client.streaming() {
                core::mem::take(&mut wait)
            } else {
                Duration::ZERO
            };
            let now = Instant::now();
            let may = client.may_ask(now);
            client.gone |= !gather(&client.heard, patience, may, &mut heard);
            client.allowance -= heard.len() as f64;
            // Looked at every pass, so that how long a client has been
            // idle is known when its place is wanted.
            client.idle(now);
            if !heard.is_empty() {
                client.active = now;
            }
            // A kept place is for a client that proves a key, soon.
            if client.prove_by.is_some_and(|by| now >= by) && client.authority().is_none() {
                client.prove_by = None;
                client.gone = true;
                on_event(Event::Evicted(client.peer));
            }
            for inbound in heard.drain(..) {
                match (inbound, &mut client.talk) {
                    (Inbound::Hello(protocol), _) => self.greet(client, protocol, on_event),
                    (Inbound::Rtl(command), Some(Talk::Rtl(talk))) => {
                        if let Some(signature) = talk.hear(command) {
                            self.judge(client, &signature, on_event);
                        }
                    }
                    (Inbound::Sdr(request), Some(Talk::Sdr(talk))) => match talk.hear(request) {
                        sdr::server::Heard::Kept => {}
                        sdr::server::Heard::Proof { id, signature } => {
                            let proven = self.judge(client, &signature, on_event);
                            client.send(sdr::server::judged(id, proven));
                        }
                        sdr::server::Heard::Done { ask, reply } => {
                            client.send(reply);
                            on_event(Event::Applied(client.peer, Asked::Sdr(ask)));
                        }
                    },
                    // Not its protocol's: the reading thread sends none.
                    _ => {}
                }
            }
        }
    }

    /// A newcomer is given a place, or is not.
    ///
    /// - With authority by how it came (the Unix socket, a trusted
    ///   address) it always has one: if the server is full, that of the
    ///   client with the least authority (and no more than its own) that
    ///   has been idle longest.
    /// - Without, it has one while fewer than all but the kept places
    ///   are taken; then that of a client without authority idle for
    ///   [`IDLE_EVICT`]; then, if the server holds keys and is not full,
    ///   a kept place for [`PROVE_WAIT`], to prove one in.
    fn admit(&self, clients: &mut Vec<Client>, arrival: Arrival, on_event: &mut dyn FnMut(Event)) {
        let now = Instant::now();
        let most = self.max_clients;
        let open = most - RESERVED.min(most - 1);
        let here = clients.iter().filter(|c| !c.gone).count();
        let points = match (arrival.peer.addr, arrival.trusted) {
            (None, _) => Authority::Unix.points(),
            (Some(_), true) => Authority::Address.points(),
            (Some(_), false) => 0,
        };
        // The client to make room of: the least authority first, then the
        // longest idle.
        let idlest = |clients: &mut Vec<Client>, at_most: u8, idle_for: Duration| {
            clients
                .iter_mut()
                .filter(|c| !c.gone && c.points() <= at_most)
                .map(|c| (c.points(), c.idle(now), c))
                .filter(|(_, idle, _)| *idle >= idle_for)
                .min_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)))
                .map(|(_, _, c)| {
                    c.gone = true;
                    c.peer
                })
        };
        let mut prove_by = None;
        if points > 0 {
            if here >= most {
                match idlest(clients, points, Duration::ZERO) {
                    Some(peer) => on_event(Event::Evicted(peer)),
                    None => return on_event(Event::TurnedAway(arrival.peer.addr)),
                }
            } else if here >= open
                && let Some(peer) = idlest(clients, 0, IDLE_EVICT)
            {
                // It took a kept place: one is made again if it can be.
                on_event(Event::Evicted(peer));
            }
        } else if here >= open {
            if let Some(peer) = idlest(clients, 0, IDLE_EVICT) {
                on_event(Event::Evicted(peer));
            } else if here < most && self.holds_keys() {
                prove_by = Some(now + PROVE_WAIT);
            } else {
                return on_event(Event::TurnedAway(arrival.peer.addr));
            }
        }
        if let Some(mut client) = Client::admit(arrival, self.hello_wait) {
            client.prove_by = prove_by;
            clients.push(client);
        }
    }

    /// Requests to the radio, samples to every listener's queue, clients
    /// in and out, until none is left (`Ok`) or the radio fails. The
    /// clients still connected then are left in `clients`; what the
    /// radio counted each time it stopped is added to `counted`.
    fn pump(
        &mut self,
        first: Arrival,
        clients: &mut Vec<Client>,
        counted: &mut Stopped,
        on_event: &mut dyn FnMut(Event),
    ) -> Result<()> {
        self.admit(clients, first, on_event);

        let mut controller = None;
        let mut running = false;
        let mut buf = vec![Iq::default(); CHUNK_SAMPLES];
        while !clients.is_empty() {
            // While serving, a listener that fails is only not heard.
            while let Ok(Some(arrival)) = self.accept() {
                self.admit(clients, arrival, on_event);
            }

            self.hear(clients, false, on_event);
            // A radio about to start is set first: its listener's
            // opening requests are waited for.
            if !running && clients.iter().any(Client::streaming) {
                self.hear(clients, true, on_event);
            }

            // Those who left — seen above, or at the last write — are
            // let go of before control is settled among the rest.
            let mut i = 0;
            while i < clients.len() {
                if clients[i].gone {
                    let client = clients.remove(i);
                    let (peer, greeted) = (client.peer, client.talk.is_some());
                    let session = client.close();
                    if greeted {
                        on_event(Event::Disconnected(peer, session));
                    }
                } else {
                    i += 1;
                }
            }
            if clients.is_empty() {
                break;
            }

            // The most authority controls, and of equals the one that
            // came last: a client that returns has the radio back from
            // the connection it lost, which may still look alive.
            // Without any authority: the longest connected, unless
            // control is only for those with authority.
            let greeted = || clients.iter().filter(|c| c.talk.is_some());
            let leader = greeted()
                .filter(|c| c.authority().is_some())
                .max_by_key(|c| c.points())
                .or(greeted().next().filter(|_| !self.restricted))
                .map(|c| c.peer);
            match leader {
                Some(peer) if controller != Some(peer.id) => on_event(Event::Controls(peer)),
                // (Said only to someone: a client not yet greeted may
                // be the next to control.)
                None if controller.is_some() && greeted().next().is_some() => {
                    on_event(Event::Uncontrolled)
                }
                _ => {}
            }
            controller = leader.map(|peer| peer.id);
            for client in clients.iter_mut() {
                let (points, controls) = (client.points(), controller == Some(client.peer.id));
                if let Some(Talk::Sdr(talk)) = &mut client.talk
                    && let Some(standing) = talk.standing(points, controls)
                {
                    client.send(standing);
                }
            }

            // What was asked of the radio: the controlling client's is
            // done, anyone else's dropped, each as its protocol has it.
            let mut changed = false;
            for client in clients.iter_mut() {
                let controls = controller == Some(client.peer.id);
                let (done, replies): (Vec<(Asked, Verdict)>, Vec<u8>) = match &mut client.talk {
                    Some(Talk::Rtl(talk)) => {
                        let done = talk.put(&mut self.radio, controls);
                        let done = done.into_iter().map(|(c, v)| (Asked::Rtl(c), v));
                        (done.collect(), Vec::new())
                    }
                    Some(Talk::Sdr(talk)) => {
                        let (done, replies) = talk.put(&mut self.radio, controls);
                        let done = done.into_iter().map(|(a, v)| (Asked::Sdr(a), v));
                        (done.collect(), replies)
                    }
                    None => continue,
                };
                if !replies.is_empty() {
                    client.send(replies);
                }
                for (asked, verdict) in done {
                    on_event(match verdict {
                        Verdict::Done => {
                            changed = true;
                            Event::Applied(client.peer, asked)
                        }
                        Verdict::Refused(e) => Event::Refused(client.peer, asked, e),
                        Verdict::NotInControl => Event::Ignored(client.peer, asked),
                    });
                }
            }
            // The radio is set otherwise: every `SDR0` client hears how,
            // ahead of the samples that are under it.
            if changed {
                let state: Arc<[u8]> = Arc::from(sdr::server::state(&self.radio));
                for client in clients.iter_mut() {
                    if let Some(Talk::Sdr(_)) = client.talk {
                        client.send(state.clone());
                    }
                }
            }

            if !clients.iter().any(Client::streaming) {
                // Nobody listens: the radio rests.
                if core::mem::take(&mut running) {
                    *counted += self.radio.stop()?;
                }
                thread::sleep(IDLE_POLL);
                continue;
            }
            running = true;
            let n = self.radio.read(&mut buf)?;
            if n == 0 {
                continue;
            }
            // One read, once in each form a listener takes it in:
            // `rtl_tcp`'s, and `SDR0`'s in each format asked for.
            let samples = &buf[..n];
            let mut forms: [Option<Arc<[u8]>>; 1 + Format::ALL.len()] = Default::default();
            for client in clients.iter_mut().filter(|c| c.streaming()) {
                let format = match &client.talk {
                    Some(Talk::Sdr(talk)) => Some(talk.format()),
                    _ => None,
                };
                let form = &mut forms[format.map_or(0, |f| 1 + f as usize)];
                let chunk = form.get_or_insert_with(|| match format {
                    None => Arc::from(rtl::server::samples(samples)),
                    Some(format) => Arc::from(sdr::server::samples(self.read, format, samples)),
                });
                client.offer(chunk);
            }
            self.read += n as u64;
        }
        Ok(())
    }
}

/// What has arrived into `out`, `most` of it at most, waiting `quiet`
/// for the first and for each next (a few times `quiet` at most in all).
/// `false` once the client is gone.
fn gather(heard: &Receiver<Inbound>, quiet: Duration, most: usize, out: &mut Vec<Inbound>) -> bool {
    let give_up = Instant::now() + quiet * 10;
    while out.len() < most {
        let wait = quiet.min(give_up.saturating_duration_since(Instant::now()));
        let got = if wait.is_zero() {
            heard
                .try_recv()
                .map_err(|e| e == TryRecvError::Disconnected)
        } else {
            heard
                .recv_timeout(wait)
                .map_err(|e| e == RecvTimeoutError::Disconnected)
        };
        match got {
            Ok(inbound) => out.push(inbound),
            Err(gone) => return !gone,
        }
    }
    true
}
