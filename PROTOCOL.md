# The sdr-net protocols

`sdr-net` serves one radio to many clients, on one port, in two
protocols:

- **`SDR0`** — framed, self-describing, with a reply to every request. It
  describes the radio as what it is (an RTL-SDR, a HackRF, a USRP).
- **`rtl_tcp`** — the existing protocol, unchanged, for the programs that
  already speak it. Every radio is presented as an RTL-SDR.

This document specifies both as `sdr-net` implements them. The code is in
`src/sdr/` and `src/rtl/`.

- [1. Choosing a protocol](#1-choosing-a-protocol)
- [2. SDR0](#2-sdr0)
- [3. rtl_tcp](#3-rtl_tcp)
- [4. Control and authority](#4-control-and-authority)
- [5. Security](#5-security)
- [6. Constants](#6-constants)

## 1. Choosing a protocol

The client's first bytes decide.

| The client opens with | Protocol |
|---|---|
| a hello: the three bytes `SDR` and one version byte | `SDR0` |
| an `rtl_tcp` command (opcode `0x01`–`0x0e`, or `0xed`) | `rtl_tcp`; those bytes are the start of its first command |
| nothing for 200 ms | `rtl_tcp` |
| anything else | none: the connection is closed unanswered |

- The name is matched whole: `SDX0` or a lone `S` is not a hello.
- An `rtl_tcp` client's **first** command must have an opcode the
  protocol defines. This is what keeps another protocol's opening (an
  HTTP request, a TLS handshake) from being read as radio commands. After
  the first, an unknown opcode is refused and passed over, as `rtl_tcp`
  itself passes over it.
- No `rtl_tcp` opcode is `S` (0x53), so a command is never mistaken for a
  hello.
- Stock `rtl_tcp` clients send no hello. One that sends a command on
  connecting is recognised at once; one that waits silently for the
  header receives it after the 200 ms wait (`Server::hello_wait`).
- The decision is made once per connection and never revisited.

## 2. SDR0

### 2.1 Hello

The client sends four bytes: the name `SDR` and a version. The version
this document describes is the ASCII character `0` (0x30).

```text
C → S    53 44 52 30        "SDR0"
S → C    53 44 52 30        "SDR0"
```

The server answers with the version **it** speaks, whichever version the
client named. A client that sent `SDR1` and hears `SDR0` knows it has
reached a version-0 server and must speak version 0 or disconnect.

After the hello, everything in both directions is a frame.

### 2.2 Frames

```text
+--------+----------------+---------------------+
| kind   | length         | payload             |
| 1 byte | 4 bytes, u32   | `length` bytes      |
+--------+----------------+---------------------+
```

| Type | Encoding |
|---|---|
| `u8`, `u16`, `u32`, `u64` | unsigned, big-endian |
| `f64` | IEEE 754 double, big-endian. Used for every frequency (Hz), sample rate (samples per second) and gain (dB) |
| `bool` | one byte, 0 or 1 (a server reads any non-zero as 1) |
| string | `u16` length, then that many bytes of UTF-8 |
| stage | one byte: 0 amp, 1 LNA, 2 mixer, 3 VGA, 4 PGA |

Rules that let the protocol grow:

- **A frame of an unknown kind is skipped** by its length, by both sides.
  The server sends no reply to one.
- A payload may be longer than this document describes; a receiver reads
  the fields it knows.
- The server closes the connection if a client frame's length exceeds
  1024 bytes. A client should accept server frames up to 16 MiB.

Server messages use kinds `0x01`–`0x0f`; client requests use `0x10` and
up.

### 2.3 The server's greeting

Immediately after its `SDR0`, the server sends, in this order:

1. `Radio` — what the radio is
2. `State` — how it is set
3. `Challenge` — only if the server holds keys
4. `Control` — this client's standing

No samples are sent until the client asks ([2.6](#26-samples)).

### 2.4 Server messages

#### `0x01` Radio

Sent once, first.

| Field | Type | |
|---|---|---|
| kind | `u8` | 0 other, 1 RTL-SDR, 2 HackRF, 3 USRP |
| native bits | `u8` | bits per I or Q at the converter |
| frequency low, high | 2 × `f64` | tunable range, Hz |
| rate low, high | 2 × `f64` | sample rates, samples per second |
| label | string | product and serial, for a person (a HackRF One and a HackRF Pro differ here) |
| stage count | `u8` | |
| per stage: | | in signal order |
| — stage | stage | |
| — level count | `u16` | |
| — levels | count × `f64` | the dB of each level, lowest index first |

A stage is set by **level** (an index into its list), so one step is
always exactly one hardware step.

#### `0x02` State

Sent in the greeting and again after every change to the radio, **to
every `SDR0` client**, whoever made the change and in whichever protocol.

| Field | Type | |
|---|---|---|
| frequency | `f64` | Hz, where the radio actually landed |
| rate | `f64` | samples per second |
| gain | `f64` | overall, dB, as the radio counts it |
| stage count | `u8` | |
| per stage: stage, level | stage, `u16` | |

A `State` frame is queued in the same stream as the samples: the
`Samples` frames after it were taken under it.

#### `0x03` Samples

| Field | Type | |
|---|---|---|
| index | `u64` | the number of this frame's first sample |
| format | `u8` | see [2.6](#26-samples) |
| samples | rest of the payload | I then Q, repeated |

#### `0x04` Reply

One for every request the server understood.

| Field | Type | |
|---|---|---|
| id | `u32` | the request's |
| status | `u8` | 0 done, 1 refused, 2 not in control |
| message | string | for status 1, why (the driver's own words); otherwise empty |

#### `0x05` Control

Sent in the greeting and whenever either value changes.

| Field | Type | |
|---|---|---|
| points | `u8` | this client's authority; 0 is none ([4](#4-control-and-authority)) |
| controls | `bool` | whether this client's requests of the radio are carried out |

#### `0x06` Challenge

Sent in the greeting if the server holds keys.

| Field | Type |
|---|---|
| nonce | 32 bytes, unique to this connection |

### 2.5 Client requests

Every request's payload begins with an **id**, a `u32` the client
chooses. The reply carries it back.

| Kind | Request | After the id | Who may |
|---|---|---|---|
| `0x10` | frequency | Hz, `f64` | controller |
| `0x11` | sample rate | samples per second, `f64` | controller |
| `0x12` | overall gain | dB, `f64`, on the radio's own scale | controller |
| `0x13` | stage level | stage, level `u16` | controller |
| `0x14` | tuner AGC | `bool` | controller |
| `0x15` | digital AGC | `bool` | controller |
| `0x16` | frequency correction | ppm, `f64` | controller |
| `0x17` | bias tee | `bool` | controller |
| `0x18` | filter bandwidth | Hz, `f64` | controller |
| `0x20` | stream | `bool`: samples to this client on or off | anyone |
| `0x21` | format | `u8`: this client's sample format | anyone |
| `0x22` | prove | 64-byte signature ([2.7](#27-proving-a-key)) | anyone |

- A **controller** request from a client that does not control gets
  status 2 and changes nothing.
- A request the radio cannot honour gets status 1 with the reason, and
  changes nothing.
- A request that changed the radio gets status 0, followed by a `State`
  frame.
- Replies are matched by id, **not by order**: `stream`, `format` and
  `prove` are answered as they arrive, requests of the radio slightly
  later.
- A request whose payload cannot be parsed is treated as an unknown
  frame: skipped, with no reply.
- A sample-rate change restarts the radio's stream: expect a short gap in
  the samples.

### 2.6 Samples

Samples are sent only after `stream` on, so a client can inspect or set
a radio without receiving megabytes per second. The radio itself is
stopped while no client of either protocol wants samples.

| Format | Name | Each of I and Q | Bytes per sample |
|---|---|---|---|
| 0 | `cu8` | unsigned 8-bit, 128 is zero | 2 |
| 1 | `cs8` | signed 8-bit | 2 |
| 2 | `cs16` | signed 16-bit, **little-endian**, full scale ±32768 | 4 |

- The default is the narrowest format that loses nothing: `cs8` for a
  radio of 8 bits or fewer, `cs16` for a wider one.
- Narrower radios are left-justified in wider formats (an 8-bit radio in
  `cs16` has a zero low byte); wider radios are cut to their top 8 bits
  in the 8-bit formats. A USRP's samples are 16 bits wide as UHD delivers
  them (its converter is 12-bit; the low bits are real), so in the 8-bit
  formats a signal below 1/256 of full scale is reduced to its sign.
- Sample data is little-endian in `cs16` because that is what every tool
  that reads IQ files expects; frame headers and fields stay big-endian.

**The index** counts every sample the server has read from the radio
since it started. A frame's index should equal the previous frame's index
plus its sample count. If it is larger, the difference is the number of
samples that were **dropped for this client** because it read too slowly
(each client has its own queue of about 16 MiB). Samples the radio itself
lost upstream are not visible in the index.

A frame carries at most 32,768 samples.

### 2.7 Proving a key

A server that holds Ed25519 public keys sends a `Challenge`. A client
that holds the matching private key answers with `prove`:

```text
message   = "sdr-net control" 00 || nonce        (16 + 32 = 48 bytes)
signature = Ed25519(private key, message)        (64 bytes, plain Ed25519, no prehash)
```

- Status 0: a key the server holds made that signature. A `Control` frame
  follows with the client's new points.
- Status 1: no key matched, or the connection has no challenge left.
- **A connection has one try.** To try again, reconnect.

### 2.8 A worked example

Captured from a server on an RTL-SDR. `C:` is the client, `S:` the
server; `|` separates a frame's header from its payload.

The greeting:

```text
C: 53 44 52 30                                     "SDR0"
S: 53 44 52 30                                     "SDR0"

S: 01 00 00 01 c1 |                                Radio, 449 bytes
   01                                              kind = RTL-SDR
   08                                              8 bits
   41 84 06 f4 00 00 00 00                         from 42,000,000 Hz
   41 d9 54 fc 40 00 00 00                         to 1,700,000,000 Hz
   41 2b 9e 50 00 00 00 00                         from 905,000 samples/s
   41 45 f9 00 00 00 00 00                         to 2,880,000 samples/s
   00 13  4d 69 6d 6f 53 44 52 20 73 65
          72 69 61 6c 20 4e 61 6e 6f               "MimoSDR serial Nano"
   03                                              3 stages
   01  00 10  (16 × f64)                           LNA:   0 … 36 dB
   02  00 10  (16 × f64)                           mixer: 0 … 18 dB
   03  00 10  (16 × f64)                           VGA:   0 … 55 dB

S: 02 00 00 00 22 |                                State, 34 bytes
   41 97 d7 84 19 f0 a0 00                         100,000,006.48 Hz
   41 3f 40 00 00 00 00 00                         2,048,000 samples/s
   40 4e 80 00 00 00 00 00                         61 dB
   03  01 00 08  02 00 08  03 00 08                LNA 8, mixer 8, VGA 8

S: 05 00 00 00 02 | 00 01                          Control: 0 points, in control
```

Set the frequency to 99.5 MHz (id 1): done, then the new state.

```text
C: 10 00 00 00 0c | 00 00 00 01  41 97 b8 ff 80 00 00 00
S: 04 00 00 00 07 | 00 00 00 01  00  00 00         Reply: id 1, done, ""
S: 02 00 00 00 22 | 41 97 b8 ff 93 d6 20 00 …      State: 99,500,004.96 Hz
```

Set the rate to 3.2 Msps (id 2): refused, with the driver's reason, and
no `State`.

```text
C: 11 00 00 00 0c | 00 00 00 02  41 48 6a 00 00 00 00 00
S: 04 00 00 00 a6 | 00 00 00 02  01  00 9f  "[rtl] unsupported: rate 3.200000 Msps is above …"
```

Set the LNA to level 12 (id 3):

```text
C: 13 00 00 00 07 | 00 00 00 03  01  00 0c
S: 04 00 00 00 07 | 00 00 00 03  00  00 00         Reply: id 3, done
S: 02 00 00 00 22 | …  40 51 40 00 00 00 00 00  03  01 00 0c  02 00 08  03 00 08
                                                   State: 69 dB; LNA 12, mixer 8, VGA 8
```

Ask for samples (id 4):

```text
C: 20 00 00 00 05 | 00 00 00 04  01
S: 04 00 00 00 07 | 00 00 00 04  00  00 00         Reply: id 4, done
S: 03 00 00 40 09 | 00 00 00 00 00 00 00 00  01  fe ff fe fe 00 fe …
                                                   Samples: index 0, cs8, 8192 samples
S: 03 00 01 00 09 | 00 00 00 00 00 00 20 00  01  00 ff 00 ff ff 01 …
                                                   Samples: index 8192, cs8, 32768 samples
```

## 3. rtl_tcp

Served as `rtl_tcp` itself serves it, so stock clients work unmodified.
All integers are big-endian.

### 3.1 Server to client

**The header**, once, 12 bytes:

| Bytes | Field | |
|---|---|---|
| 0–3 | magic | `52 54 4c 30`, `RTL0` (the last byte is the character `0`) |
| 4–7 | tuner type | `u32`. Always 5 (R820T), whatever the radio |
| 8–11 | gain count | `u32`. Always 29 |

Every radio is announced as an R820T because clients pick their gain
control by tuner type, and an unknown type often gets none.

**Then samples**, with no framing: unsigned 8-bit I then Q, 128 is zero,
for as long as the client stays. A wider radio's samples are cut to their
top 8 bits.

### 3.2 Client to server

Commands of 5 bytes each: an opcode and a `u32` parameter. None is ever
answered.

| Opcode | Command | Parameter | Here |
|---|---|---|---|
| `0x01` | frequency | Hz | applied |
| `0x02` | sample rate | samples per second | applied; restarts the radio's stream |
| `0x03` | gain mode | 0 auto, 1 manual | tuner AGC on an RTL-SDR; elsewhere manual is accepted and auto refused |
| `0x04` | gain | tenths of a dB | applied, on `rtl_tcp`'s scale (below) |
| `0x05` | frequency correction | ppm, signed | applied |
| `0x06` | IF stage gain | stage ≪ 16 \| tenths of a dB | refused |
| `0x07` | test mode | 0 or 1 | on is refused |
| `0x08` | RTL2832 AGC | 0 or 1 | the demodulator's AGC on an RTL-SDR; elsewhere off is accepted and on refused |
| `0x09` | direct sampling | 0, 1 or 2 | 1 and 2 are refused |
| `0x0a` | offset tuning | 0 or 1 | on is refused |
| `0x0b` | RTL crystal | Hz | refused |
| `0x0c` | tuner crystal | Hz | refused |
| `0x0d` | gain by index | index into the 29 steps | applied |
| `0x0e` | bias tee | 0 or 1 | a HackRF's antenna power; refused elsewhere |
| `0xed` | proof | 4 bytes of a signature ([3.3](#33-proving-a-key-in-rtl_tcp)) | `sdr-net`'s addition |
| other | | | refused |

- Turning **off** something a radio does not have is accepted, not
  refused: the client already has what it asked for. (Gqrx sends several
  such commands on connecting.) The same holds for the AGC requests in
  `SDR0`. The bias tee goes to the driver either way: a USRP, which has
  none, accepts off; an RTL-SDR's driver answers neither, because it has
  not established which way the pin works.
- "Refused" means logged on the server and otherwise ignored. The client
  is not told, because the protocol has no way to tell it. The same goes
  for a command from a client that does not control the radio.
- **Gain** on an RTL-SDR means what `rtl_tcp` means: the LNA and mixer
  codes librtlsdr would write for that value, with the VGA fixed. The 29
  steps are librtlsdr's R820T table (0.0 to 49.6 dB). On other radios the
  dB value goes to the driver as it is, and the 29 steps are spread
  evenly over the radio's range.
- Several commands for the same setting that arrive together (a tuning
  dial being dragged) are collapsed to the last one.

### 3.3 Proving a key in rtl_tcp

`sdr-net` adds one exchange, built so that a client or server that does
not know it is unaffected.

If the server holds keys, 40 bytes follow the header, before the samples:

| Bytes | |
|---|---|
| 0–7 | `73 64 72 2d 6e 65 74 01`: `sdr-net` and a 0x01 byte |
| 8–39 | the nonce, 32 bytes |

A stock client reads these as its first 20 samples. A client that knows
the exchange checks for the mark: if it is absent, the server holds no
keys and those 40 bytes are samples.

The client signs exactly as in [2.7](#27-proving-a-key) and sends the
64-byte signature as sixteen commands of opcode `0xed`, four bytes of the
signature in each parameter, in order. A stock `rtl_tcp` server ignores
them. There is no reply; the client learns the result by whether its
commands take effect.

## 4. Control and authority

Every client receives the same samples. At most one **controls** the
radio.

**If the server has no authority configured**, the client connected
longest controls. When it leaves, the next-longest takes over.

**If any authority is configured**, only a client with authority can
control. A client without it only listens; connecting to an otherwise
idle server, it hears the radio as it was last set.

Authority is counted in points, which add up:

| Points | For |
|---|---|
| 4 | proving a key the server holds |
| 2 | connecting over the server's Unix socket |
| 1 | connecting from an address the server trusts |

| Total | A client that |
|---|---|
| 6 | came over the Unix socket and proved a key |
| 5 | came from a trusted address and proved a key |
| 4 | proved a key, from any other address |
| 2 | came over the Unix socket |
| 1 | came from a trusted address |

- The client with the most points controls.
- A client with more points takes control **the moment** it connects or
  proves its key.
- Between clients with equal points, the one that connected **last**
  controls. A client that reconnects therefore outranks its own lost
  connection, which the server may not yet know is dead.
- Configuring any source of authority restricts control, even if the
  list of keys or of addresses given is empty.
- When the controller leaves, the remaining client with the most points
  takes over. If none has any, nobody controls and the radio stays as
  set.

An `SDR0` client is told its points and whether it controls in `Control`
frames. An `rtl_tcp` client is not told.

### Limits

These keep one client from costing the others anything.

| Limit | Default | When reached |
|---|---|---|
| Clients at once | 32 | see below |
| Places kept for clients with authority | 3 | |
| Samples queued per client | about 16 MiB | further samples are dropped for that client |
| Other frames queued per client, beyond that | 1 MiB | the client is disconnected |
| Requests seen to at once per client | 64 | the rest wait in the client's connection |
| Requests seen to per second per client, sustained | 200 | the same |

When the places open to anyone are taken:

- A newcomer **without authority** gets the place of a client without
  authority that has been idle (no request, no byte taken) for 10
  seconds, if there is one. Failing that, if the server holds keys and
  is not full, it is let into a kept place for 3 seconds to prove a key.
  Otherwise it is closed unanswered.
- A newcomer **with authority** by how it came (the Unix socket, a
  trusted address) always gets a place. If the server is full, it takes
  that of the idlest client with the fewest points, no more than its
  own.

A client that is reading its samples is not idle.

## 5. Security

- **Listening is open.** Any client that can reach the port receives the
  samples. Authority governs control only.
- **A proven key authenticates the opening of a connection, not what
  follows.** Requests after the proof are not signed, and nothing is
  encrypted.
  - Another client cannot exploit this: it would have to forge TCP
    segments into someone else's connection blind.
  - A party **in the traffic path** (a router, an access point, a host
    that has poisoned ARP on a shared LAN) can inject requests into a
    proven connection or take it over. It can also simply cut the
    connection, which no signature would prevent.
  - What such a party gains is the controls of a receiver. Nothing is
    transmitted, but the controls include a HackRF's RF amplifier and
    the DC power on its antenna port.
- **A trusted address is not proof of identity.** It relies on the same
  network being trustworthy, with no key behind it. It also trusts every
  program on that machine: `rtl_tcp` has no handshake, so anything there
  that can open a TCP connection and send bytes can send commands. The
  first-command rule ([1](#1-choosing-a-protocol)) stops a web page from
  doing so through a browser, since a browser's request cannot begin with
  an `rtl_tcp` opcode.
- **Without authority configured, the first client to connect controls
  the radio**, whoever it is.
- **Values are checked before they reach a radio**: a frequency, rate,
  gain, correction or bandwidth that is not a finite number is refused,
  as is a frequency outside the range the radio reports.
- **A relay is possible** if a client can be induced to connect to a
  hostile server, which can pass on a challenge from the real one. The
  signature does not bind the server's identity.
- Across a network you do not trust, carry the connection in a tunnel
  (SSH, WireGuard).

## 6. Constants

| | Value |
|---|---|
| Default port | 1234 |
| `SDR0` hello | `53 44 52 30` |
| `rtl_tcp` header magic | `52 54 4c 30` |
| Wait for a hello | 200 ms |
| Frame header | 5 bytes |
| Largest client frame | 1024 bytes of payload |
| Largest server frame a client should accept | 16 MiB of payload |
| Most samples in one frame | 32,768 |
| Per-client queue of samples | about 16 MiB |
| Clients at once | 32 by default, 3 of them kept for authority |
| Requests per client | a burst of 64, then 200 a second |
| Signed message | `"sdr-net control\0"` then the 32-byte nonce |
| `rtl_tcp` challenge mark | `73 64 72 2d 6e 65 74 01` |
| `rtl_tcp` proof opcode | `0xed`, sixteen commands |
