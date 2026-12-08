//! The frame watch: it reads the yamux frame headers that the other side sends,
//! and records for each live stream whether a FIN or a reset arrived.
//!
//! yamux 0.14 does not tell this. When a connection ends, yamux marks each stream
//! closed, and a read then gives a clean end, also on a stream that was cut. With
//! this table, a stream gives a clean end only after a FIN from the other side.
//!
//! The rules here follow yamux 0.14.1 exactly (`connection.rs`: `on_frame`,
//! `on_data`, `on_window_update`, `on_ping`, `is_valid_remote_id`; `frame/io.rs`).

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard};

/// The state of one live stream, as the frames of the other side tell it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StreamEnd {
    /// No FIN and no reset has arrived.
    Open,
    /// The other side shut down its side of the stream: a clean end.
    Fin,
    /// The other side reset the stream: not a clean end.
    Reset,
}

/// The stream table of one connection: the stream ID and its state.
pub(crate) type Fins = Arc<Mutex<HashMap<u32, StreamEnd>>>;

/// The maximum number of entries in the table.
///
/// yamux has at most 512 streams on a connection. Each entry is a stream that yamux
/// made, so the table stays far below this limit. A peer that tries to pass it is
/// faulty, and the connection fails.
pub(crate) const MAX_TABLE: usize = 1024;

/// Locks the table. A panic in a different thread does not make the table wrong.
pub(crate) fn lock(fins: &Fins) -> MutexGuard<'_, HashMap<u32, StreamEnd>> {
    fins.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The size of a yamux frame header, in bytes.
const HEADER_SIZE: usize = 12;
/// The yamux frame types.
const TYPE_DATA: u8 = 0;
const TYPE_WINDOW_UPDATE: u8 = 1;
const TYPE_GO_AWAY: u8 = 3;
/// The yamux flags.
const FLAG_SYN: u16 = 1;
const FLAG_FIN: u16 = 4;
const FLAG_RST: u16 = 8;
/// yamux refuses a data body that is larger than this (`frame/io.rs`).
const MAX_BODY: u32 = 1024 * 1024;
/// The initial window of a stream. yamux refuses a first data body above it.
const DEFAULT_CREDIT: u32 = 256 * 1024;

/// Reads the yamux frame headers in the bytes that the other side sends.
///
/// The header format is in the yamux specification: version (1 byte), type (1 byte),
/// flags (2 bytes), stream ID (4 bytes) and length (4 bytes), all big-endian. Only a
/// data frame has a body, of `length` bytes. yamux reads each byte through this type,
/// in order, so the table is current before yamux acts on a frame.
pub(crate) struct FrameWatch {
    header: [u8; HEADER_SIZE],
    have: usize,
    /// The bytes of the current data body that are not yet read.
    body_left: u32,
    /// True if the other side opens the streams with odd IDs (it is the dialer).
    remote_is_dialer: bool,
    fins: Fins,
}

impl FrameWatch {
    /// Makes a frame watch. `remote_is_dialer` is true on the listening side.
    pub(crate) fn new(fins: Fins, remote_is_dialer: bool) -> Self {
        FrameWatch {
            header: [0; HEADER_SIZE],
            have: 0,
            body_left: 0,
            remote_is_dialer,
            fins,
        }
    }

    /// Reads the next bytes from the other side. An error means that yamux also
    /// fails the connection on these bytes, or that the table is full.
    pub(crate) fn feed(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            if self.body_left > 0 {
                let n = bytes.len().min(self.body_left as usize);
                bytes = &bytes[n..];
                self.body_left -= n as u32;
                continue;
            }
            let n = bytes.len().min(HEADER_SIZE - self.have);
            self.header[self.have..self.have + n].copy_from_slice(&bytes[..n]);
            self.have += n;
            bytes = &bytes[n..];
            if self.have == HEADER_SIZE {
                self.have = 0;
                self.on_header()?;
            }
        }
        Ok(())
    }

    fn on_header(&mut self) -> io::Result<()> {
        let h = self.header;
        let kind = h[1];
        let flags = u16::from_be_bytes([h[2], h[3]]);
        let id = u32::from_be_bytes([h[4], h[5], h[6], h[7]]);
        let length = u32::from_be_bytes([h[8], h[9], h[10], h[11]]);

        // yamux fails the connection on these frames (`header::decode`, `frame/io.rs`).
        if h[0] != 0 || kind > TYPE_GO_AWAY {
            return Err(faulty("a frame with an unknown version or type"));
        }
        if kind == TYPE_DATA {
            if length > MAX_BODY {
                return Err(faulty("a data frame that is too large"));
            }
            self.body_left = length;
        }

        // Only data and window update frames act on a stream. A ping or a GoAway does not.
        if kind != TYPE_DATA && kind != TYPE_WINDOW_UPDATE {
            return Ok(());
        }
        let mut fins = lock(&self.fins);
        if flags & FLAG_RST != 0 {
            // yamux resets a known stream and ignores the other flags of the frame.
            if let Some(end) = fins.get_mut(&id) {
                *end = StreamEnd::Reset;
            }
            return Ok(());
        }
        let fin = flags & FLAG_FIN != 0;
        if flags & FLAG_SYN != 0 {
            if !self.opens_a_stream(kind, id, length) || fins.contains_key(&id) {
                // yamux refuses this SYN and makes no stream.
                return Ok(());
            }
            if fins.len() >= MAX_TABLE {
                return Err(faulty("too many streams"));
            }
            fins.insert(id, if fin { StreamEnd::Fin } else { StreamEnd::Open });
            return Ok(());
        }
        if fin
            && let Some(end) = fins.get_mut(&id)
            && *end == StreamEnd::Open
        {
            *end = StreamEnd::Fin;
        }
        Ok(())
    }

    /// Returns true if yamux makes a new stream for a SYN on this frame.
    fn opens_a_stream(&self, kind: u8, id: u32, length: u32) -> bool {
        // `is_valid_remote_id`: the dialer (yamux client) uses odd IDs, the listener even IDs.
        let parity_ok = id.is_multiple_of(2) != self.remote_is_dialer;
        // ID 0 is the session. A stream with ID 0 is not a real stream.
        if id == 0 || !parity_ok {
            return false;
        }
        match kind {
            // `on_data`: the first body must fit in the initial window.
            TYPE_DATA => length <= DEFAULT_CREDIT,
            // `on_window_update`: the credit plus the initial window must not overflow.
            _ => length.checked_add(DEFAULT_CREDIT).is_some(),
        }
    }
}

fn faulty(message: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("the other side sent {message}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const DATA: u8 = 0;
    const WINDOW_UPDATE: u8 = 1;
    const PING: u8 = 2;
    const GO_AWAY: u8 = 3;
    const SYN: u16 = 1;
    const ACK: u16 = 2;
    const FIN: u16 = 4;
    const RST: u16 = 8;

    fn header(kind: u8, flags: u16, id: u32, length: u32) -> Vec<u8> {
        let mut h = vec![0u8; 12];
        h[1] = kind;
        h[2..4].copy_from_slice(&flags.to_be_bytes());
        h[4..8].copy_from_slice(&id.to_be_bytes());
        h[8..12].copy_from_slice(&length.to_be_bytes());
        h
    }

    fn data(flags: u16, id: u32, body: &[u8]) -> Vec<u8> {
        let mut f = header(DATA, flags, id, body.len() as u32);
        f.extend_from_slice(body);
        f
    }

    /// Feeds `bytes` to a new watch on the listening side, in two parts split at `at`.
    fn table_after(bytes: &[u8], at: usize) -> io::Result<HashMap<u32, StreamEnd>> {
        let fins = Fins::default();
        let mut watch = FrameWatch::new(fins.clone(), true);
        watch.feed(&bytes[..at])?;
        watch.feed(&bytes[at..])?;
        Ok(lock(&fins).clone())
    }

    /// Checks the table for each split position, and for one byte at a time.
    fn check(bytes: &[u8], expected: &[(u32, StreamEnd)]) {
        let expected: HashMap<u32, StreamEnd> = expected.iter().copied().collect();
        for at in 0..=bytes.len() {
            assert_eq!(table_after(bytes, at).unwrap(), expected, "split at {at}");
        }
        let fins = Fins::default();
        let mut watch = FrameWatch::new(fins.clone(), true);
        for byte in bytes {
            watch.feed(std::slice::from_ref(byte)).unwrap();
        }
        assert_eq!(*lock(&fins), expected, "one byte at a time");
    }

    #[test]
    fn a_data_syn_opens_a_stream_and_a_fin_ends_it() {
        let mut bytes = data(SYN, 1, b"hello");
        check(&bytes, &[(1, StreamEnd::Open)]);
        bytes.extend(data(ACK, 1, b"more"));
        check(&bytes, &[(1, StreamEnd::Open)]);
        bytes.extend(data(FIN, 1, b""));
        check(&bytes, &[(1, StreamEnd::Fin)]);
    }

    #[test]
    fn a_window_update_syn_opens_a_stream_and_a_window_update_fin_ends_it() {
        let mut bytes = header(WINDOW_UPDATE, SYN, 3, 1000);
        check(&bytes, &[(3, StreamEnd::Open)]);
        bytes.extend(header(WINDOW_UPDATE, FIN, 3, 0));
        check(&bytes, &[(3, StreamEnd::Fin)]);
    }

    #[test]
    fn a_syn_with_a_fin_opens_an_ended_stream() {
        check(&data(SYN | FIN, 5, b"all"), &[(5, StreamEnd::Fin)]);
        check(
            &header(WINDOW_UPDATE, SYN | FIN, 5, 0),
            &[(5, StreamEnd::Fin)],
        );
    }

    #[test]
    fn a_reset_marks_the_stream_reset_and_a_later_fin_does_not_change_it() {
        let mut bytes = data(SYN, 1, b"x");
        bytes.extend(data(RST | FIN, 1, b""));
        check(&bytes, &[(1, StreamEnd::Reset)]);
        bytes.extend(data(FIN, 1, b""));
        check(&bytes, &[(1, StreamEnd::Reset)]);
        let mut bytes = header(WINDOW_UPDATE, SYN, 1, 0);
        bytes.extend(header(WINDOW_UPDATE, RST, 1, 0));
        check(&bytes, &[(1, StreamEnd::Reset)]);
    }

    #[test]
    fn a_fin_after_a_reset_of_an_ended_stream_stays_reset() {
        let mut bytes = data(SYN | FIN, 1, b"x");
        bytes.extend(data(RST, 1, b""));
        check(&bytes, &[(1, StreamEnd::Reset)]);
    }

    #[test]
    fn frames_that_open_no_stream_make_no_entry() {
        // SYN with RST: yamux returns before it looks at the SYN.
        check(&data(SYN | RST, 1, b""), &[]);
        check(&header(WINDOW_UPDATE, SYN | RST, 1, 0), &[]);
        // A ping or a GoAway never opens a stream.
        check(&header(PING, SYN, 1, 0), &[]);
        check(&header(PING, SYN, 0, 7), &[]);
        check(&header(GO_AWAY, SYN, 1, 0), &[]);
        // The wrong ID parity: the dialer uses odd IDs.
        check(&data(SYN, 2, b""), &[]);
        // ID 0 is the session.
        check(&data(SYN, 0, b""), &[]);
        // A first body larger than the initial window.
        check(&data(SYN, 1, &vec![0u8; 256 * 1024 + 1]), &[]);
        // A credit that overflows.
        check(&header(WINDOW_UPDATE, SYN, 1, u32::MAX), &[]);
        // A FIN for a stream that is not in the table.
        check(&data(FIN, 7, b""), &[]);
    }

    #[test]
    fn a_second_syn_for_a_known_stream_changes_nothing() {
        let mut bytes = data(SYN, 1, b"x");
        bytes.extend(data(SYN | FIN, 1, b""));
        check(&bytes, &[(1, StreamEnd::Open)]);
    }

    #[test]
    fn the_listener_side_takes_even_ids_on_the_dialer_side() {
        let fins = Fins::default();
        let mut watch = FrameWatch::new(fins.clone(), false);
        watch.feed(&data(SYN, 1, b"")).unwrap();
        watch.feed(&data(SYN, 2, b"")).unwrap();
        assert_eq!(lock(&fins).keys().copied().collect::<Vec<_>>(), vec![2]);
    }

    #[test]
    fn a_body_that_looks_like_a_header_is_skipped() {
        let fake = header(DATA, SYN, 9, 0);
        let mut bytes = data(SYN, 1, &fake);
        bytes.extend(data(FIN, 1, b""));
        check(&bytes, &[(1, StreamEnd::Fin)]);
    }

    #[test]
    fn frames_that_fail_the_connection_are_errors() {
        let mut bad_version = data(SYN, 1, b"");
        bad_version[0] = 1;
        assert!(table_after(&bad_version, 0).is_err());
        assert!(table_after(&header(4, 0, 1, 0), 0).is_err());
        assert!(table_after(&header(DATA, 0, 1, 1024 * 1024 + 1), 5).is_err());
    }

    #[test]
    fn the_table_has_a_hard_limit() {
        let fins = Fins::default();
        let mut watch = FrameWatch::new(fins.clone(), true);
        for i in 0..MAX_TABLE as u32 {
            watch.feed(&data(SYN, 2 * i + 1, b"")).unwrap();
        }
        assert_eq!(lock(&fins).len(), MAX_TABLE);
        assert!(
            watch
                .feed(&data(SYN, 2 * MAX_TABLE as u32 + 1, b""))
                .is_err()
        );
        assert_eq!(lock(&fins).len(), MAX_TABLE);
    }
}
