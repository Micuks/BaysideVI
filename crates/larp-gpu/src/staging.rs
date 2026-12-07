//! Upload memory for bytes the CPU sends to buffers in the card's memory.
//! A user cuts a piece of `n` bytes, writes the bytes into it, and queues a
//! copy out of it; the submission that takes the copy marks the piece taken
//! by its number. Pieces are cut from arenas of [`ARENA`] bytes, and an arena
//! is cut from again once nothing waits in it and the highest submission
//! that took a piece of it has finished. A piece of more than
//! [`ARENA_PIECE_MOST`] bytes is an upload buffer of its own, which the
//! caller retires once its copy is on a queue.
//!
//! Each user keeps its own [`Staging`] behind its own lock (the buffer
//! objects' uploads, `crate::shadow`; the fed heap, `crate::heapfeed`): the
//! arenas are written only under it.
//!
//! The lock protects the arenas; the host's call that makes upload memory is
//! made with no lock held, since the submitting thread waits for the users'
//! locks. So [`Staging::cut`] never makes memory: where no arena has room
//! and none is free, or the piece is a buffer of its own, it says what is
//! wanted ([`Want`]). The user lets its lock go, has it made
//! ([`Want::make`]), takes the lock again and cuts the piece from what was
//! made ([`Staging::cut_with`]). Arenas are only ever added: one made by a
//! thread that another thread's arena overtook meanwhile is a spare.
//!
//! What the users keep for it: a piece's bytes are read and its copy queued
//! in one section of the user's lock, the cut included, so that a later
//! copy holds later bytes whichever threads make them.

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

use crate::host::host;

/// Bytes of an upload arena.
const ARENA: u64 = 16 << 20;
/// An upload of more than this gets a buffer of its own.
const ARENA_PIECE_MOST: u64 = 4 << 20;

/// Upload memory cut for one upload: the CPU writes the piece, and the
/// copy of the submission that takes it reads it.
pub(crate) struct Piece {
    pub(crate) buffer: ID3D12Resource,
    /// Where the piece begins in `buffer`.
    pub(crate) offset: u64,
    /// Where the CPU writes it (`buffer`'s mapping at `offset`).
    pub(crate) data: *mut u8,
    /// The arena it was cut from; none for a buffer of its own.
    pub(crate) arena: Option<usize>,
}

/// An upload piece whose arena supplies the buffer when the piece is sent.
pub(crate) struct IndexedPiece {
    pub(crate) own_buffer: Option<ID3D12Resource>,
    pub(crate) offset: u64,
    pub(crate) data: *mut u8,
    pub(crate) arena: Option<usize>,
}

/// One arena of upload memory.
struct Arena<Buffer> {
    buffer: Buffer,
    data: *mut u8,
    /// Bytes cut since it was last (re)started.
    used: u64,
    /// End of the last piece, before alignment padding.
    last_end: u64,
    /// Pieces cut and not yet taken by a submission.
    waiting: u32,
    /// The highest submission that took a piece of it: it is used again
    /// once that one has finished and nothing waits in it.
    sent_in: u64,
}

/// A user's arenas.
pub(crate) struct Staging<Buffer = ID3D12Resource> {
    arenas: Vec<Arena<Buffer>>,
    /// The arena pieces are cut from now.
    current: Option<usize>,
    /// The name its arenas are given on the host.
    name: &'static str,
    /// Told of every upload buffer made: whether an arena, and its bytes.
    made: fn(bool, u64),
}

// SAFETY: the arenas' mappings are written only by the holder of the
// `Staging` (each user keeps it behind its own lock); D3D12 objects are
// free-threaded.
unsafe impl<Buffer: Send> Send for Staging<Buffer> {}

impl<Buffer> Staging<Buffer> {
    /// No arenas yet. `name`: what its arenas are called on the host;
    /// `made`: told of each upload buffer made (whether an arena, bytes).
    pub(crate) const fn new(name: &'static str, made: fn(bool, u64)) -> Self {
        Self { arenas: Vec::new(), current: None, name, made }
    }

    /// A piece of `len` bytes, with `piece` bytes reserved for alignment,
    /// from the current arena, which has room for it.
    fn cut_current(&mut self, len: u64, piece: u64) -> IndexedPiece {
        let i = self.current.expect("an arena with room is current");
        let a = &mut self.arenas[i];
        let at = a.used;
        a.last_end = at + len;
        a.used = at + piece;
        a.waiting += 1;
        // SAFETY: inside the arena's mapping (`ARENA` bytes).
        IndexedPiece { own_buffer: None, offset: at, data: unsafe { a.data.add(at as usize) }, arena: Some(i) }
    }

    /// Extends the current arena's last queued piece without taking another piece.
    pub(crate) fn try_extend_last(&mut self, arena_idx: usize, expected_end: u64, add_len: u64) -> Option<*mut u8> {
        if self.current != Some(arena_idx) {
            return None;
        }
        let a = &mut self.arenas[arena_idx];
        if a.waiting == 0 || a.last_end != expected_end {
            return None;
        }
        let new_end = expected_end.checked_add(add_len)?;
        if new_end > ARENA {
            return None;
        }
        a.last_end = new_end;
        a.used = new_end.max(1).next_multiple_of(16);
        // SAFETY: the extension fits in the arena's mapping.
        Some(unsafe { a.data.add(expected_end as usize) })
    }

    /// A piece cut from arena `arena` is taken by submission `number`.
    /// The arena is used again once that submission has finished.
    pub(crate) fn taken(&mut self, arena: Option<usize>, number: u64) {
        if let Some(i) = arena {
            let a = &mut self.arenas[i];
            a.waiting = a.waiting.saturating_sub(1);
            a.sent_in = a.sent_in.max(number);
        }
    }
}

impl Staging {
    /// Upload memory for `len` bytes: from an arena, or a buffer of its own
    /// over [`ARENA_PIECE_MOST`]. Makes nothing: where that takes upload
    /// memory not yet made, what is wanted, which the caller makes with its
    /// lock let go and cuts from with [`Staging::cut_with`].
    pub(crate) fn cut(&mut self, len: u64) -> Result<Piece, Want> {
        self.cut_indexed(len).map(|piece| self.shared_piece(piece))
    }

    fn cut_indexed(&mut self, len: u64) -> Result<IndexedPiece, Want> {
        let (name, made) = (self.name, self.made);
        let want = |own| Want { len, own, name, made };
        if len > ARENA_PIECE_MOST {
            return Err(want(true));
        }
        let piece = len.max(1).next_multiple_of(16);
        if self.current.is_none_or(|i| self.arenas[i].used + piece > ARENA) {
            let finished = crate::host::finished();
            let current = self.current;
            let free = self
                .arenas
                .iter()
                .enumerate()
                .position(|(i, a)| Some(i) != current && a.waiting == 0 && a.sent_in <= finished);
            let Some(i) = free else {
                return Err(want(false));
            };
            self.arenas[i].used = 0;
            self.arenas[i].last_end = 0;
            self.current = Some(i);
        }
        Ok(self.cut_current(len, piece))
    }

    /// Upload memory for `len` bytes from `made` (a [`Want`]'s, made with
    /// no lock held): a buffer of its own is the piece; an arena is added
    /// to the arenas, becomes the current one if that has no room for the
    /// piece, and the piece is cut from the current one. `Err(made)`, with
    /// nothing changed, where `made` cannot hold the piece (an arena for a
    /// piece over [`ARENA_PIECE_MOST`], a buffer of its own shorter than
    /// `len`): never for the `len` of the [`Want`] it was made for. The
    /// caller drops it with its lock let go.
    pub(crate) fn cut_with(&mut self, len: u64, made: Made) -> Result<Piece, Made> {
        self.cut_with_indexed(len, made).map(|piece| self.shared_piece(piece))
    }

    fn cut_with_indexed(&mut self, len: u64, made: Made) -> Result<IndexedPiece, Made> {
        if made.own {
            if made.len < len {
                return Err(made);
            }
            return Ok(IndexedPiece { own_buffer: Some(made.buffer), offset: 0, data: made.data, arena: None });
        }
        if len > ARENA_PIECE_MOST {
            return Err(made);
        }
        self.arenas.push(Arena { buffer: made.buffer, data: made.data, used: 0, last_end: 0, waiting: 0, sent_in: 0 });
        let piece = len.max(1).next_multiple_of(16);
        if self.current.is_none_or(|i| self.arenas[i].used + piece > ARENA) {
            self.current = Some(self.arenas.len() - 1);
        }
        Ok(self.cut_current(len, piece))
    }

    /// [`Staging::cut_with`] of `made` where there is some and it holds the
    /// piece, else [`Staging::cut`]. What of `made` is not used stays in it,
    /// for the caller to drop with its lock let go.
    pub(crate) fn cut_from(&mut self, len: u64, made: &mut Option<Made>) -> Result<Piece, Want> {
        match made.take().map(|m| self.cut_with(len, m)) {
            Some(Ok(piece)) => Ok(piece),
            Some(Err(m)) => {
                *made = Some(m);
                self.cut(len)
            }
            None => self.cut(len),
        }
    }

    /// [`Staging::cut_from`] with the arena index in place of a buffer clone.
    pub(crate) fn cut_from_indexed(&mut self, len: u64, made: &mut Option<Made>) -> Result<IndexedPiece, Want> {
        match made.take().map(|m| self.cut_with_indexed(len, m)) {
            Some(Ok(piece)) => Ok(piece),
            Some(Err(m)) => {
                *made = Some(m);
                self.cut_indexed(len)
            }
            None => self.cut_indexed(len),
        }
    }

    fn shared_piece(&self, piece: IndexedPiece) -> Piece {
        let IndexedPiece { own_buffer, offset, data, arena } = piece;
        let buffer = own_buffer.unwrap_or_else(|| self.arena_buffer(arena.expect("arena index")).clone());
        Piece { buffer, offset, data, arena }
    }

    /// The submission's references to the arenas, in arena index order.
    pub(crate) fn snapshot_arena_buffers(&self) -> Vec<ID3D12Resource> {
        self.arenas.iter().map(|a| a.buffer.clone()).collect()
    }

    pub(crate) fn arena_buffer(&self, index: usize) -> &ID3D12Resource {
        &self.arenas[index].buffer
    }
}

/// Upload memory a [`Staging::cut`] wants made: an arena, or a buffer of
/// its own of `len` bytes.
pub(crate) struct Want {
    len: u64,
    own: bool,
    name: &'static str,
    made: fn(bool, u64),
}

impl Want {
    /// Makes it on the host, with no lock of the user's held (the host's
    /// call may wait). `None` if the host made no upload buffer.
    pub(crate) fn make(self) -> Option<Made> {
        let host = host()?;
        let bytes = if self.own { self.len } else { ARENA };
        let (buffer, data) = host.upload_buffer(crate::hostmem::Pool::Upload, bytes)?;
        if !self.own {
            let name = self.name;
            crate::host::name(&buffer, || name.into());
        }
        (self.made)(!self.own, bytes);
        Some(Made { buffer, data, own: self.own, len: bytes })
    }
}

/// Upload memory made for a [`Want`], for [`Staging::cut_with`].
pub(crate) struct Made {
    buffer: ID3D12Resource,
    data: *mut u8,
    own: bool,
    len: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn staging() -> Staging<Box<[u8]>> {
        let mut staging = Staging::new("test arena", |_, _| {});
        let mut buffer = vec![0; ARENA as usize].into_boxed_slice();
        let data = buffer.as_mut_ptr();
        staging.arenas.push(Arena { buffer, data, used: 0, last_end: 0, waiting: 0, sent_in: 0 });
        staging.current = Some(0);
        staging
    }

    #[test]
    fn extends_from_unpadded_end_and_takes_one_piece() {
        let mut staging = staging();
        let piece = staging.cut_current(13, 16);
        assert_eq!(staging.try_extend_last(0, 13, 7), Some(piece.data.wrapping_add(13)));
        let arena = &staging.arenas[0];
        assert_eq!((arena.last_end, arena.used, arena.waiting), (20, 32, 1));

        staging.taken(piece.arena, 7);
        let arena = &staging.arenas[0];
        assert_eq!((arena.waiting, arena.sent_in), (0, 7));
        assert_eq!(staging.try_extend_last(0, 20, 1), None);
        assert_eq!(staging.cut_current(1, 16).offset, 32);
    }

    #[test]
    fn extension_rejects_wrong_arena_wrong_end_and_overflow() {
        let mut staging = staging();
        staging.arenas[0].used = ARENA - 16;
        let piece = staging.cut_current(13, 16);
        let end = ARENA - 3;
        assert_eq!(staging.try_extend_last(1, end, 1), None);
        assert_eq!(staging.try_extend_last(0, end - 1, 1), None);
        assert_eq!(staging.try_extend_last(0, end, 4), None);
        assert_eq!(staging.try_extend_last(0, end, u64::MAX), None);
        assert_eq!(staging.try_extend_last(0, end, u64::MAX - end), None);
        let arena = &staging.arenas[0];
        assert_eq!((arena.last_end, arena.used, arena.waiting), (end, ARENA, 1));

        assert_eq!(staging.try_extend_last(0, end, 3), Some(piece.data.wrapping_add(13)));
        let arena = &staging.arenas[0];
        assert_eq!((arena.last_end, arena.used, arena.waiting), (ARENA, ARENA, 1));
    }
}
