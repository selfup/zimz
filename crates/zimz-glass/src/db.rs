// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

//! [`GlassDb`]: an opened single-file glass database.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap};

use crate::pack::{Reader, push_uint, push_uint_preserving_sort};
use crate::position::PositionReader;
use crate::postlist::{PostList, first_chunk_key, parse_key_cow};
use crate::table::{Cursor, MAX_KEY_LEN};
use crate::version::{TableKind, VersionBlock};
use crate::{Error, Result};

/// A read-only glass database over a byte slice (typically a zero-copy slice of a
/// memory-mapped ZIM at the index item's offset).
#[derive(Debug, Clone)]
pub struct GlassDb<'a> {
    data: &'a [u8],
    version: VersionBlock,
}

/// Statistics of a value slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValueStats {
    pub freq: u32,
    pub lower: Vec<u8>,
    pub upper: Vec<u8>,
}

/// One term of the POSTLIST table with its statistics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TermEntry {
    pub term: Vec<u8>,
    pub term_freq: u32,
    pub coll_freq: u64,
}

impl<'a> GlassDb<'a> {
    pub fn open(data: &'a [u8]) -> Result<Self> {
        let version = VersionBlock::parse(data)?;
        if data.len() < version.block_size() as usize {
            return Err(Error::corrupt("database is shorter than one block"));
        }
        Ok(Self { data, version })
    }

    pub fn version(&self) -> &VersionBlock {
        &self.version
    }

    pub fn len(&self) -> usize {
        self.data.len()
    }

    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    pub fn doc_count(&self) -> u32 {
        self.version.stats.doc_count
    }

    pub fn last_docid(&self) -> u32 {
        self.version.stats.last_docid
    }

    pub fn total_doclen(&self) -> u64 {
        self.version.stats.total_doclen
    }

    #[allow(clippy::cast_precision_loss)]
    pub fn avg_doclen(&self) -> f64 {
        if self.doc_count() == 0 {
            0.0
        } else {
            self.total_doclen() as f64 / f64::from(self.doc_count())
        }
    }

    /// Whether the POSITION table exists (title indexes only; fulltext indexes are
    /// written without positions).
    pub fn has_positions(&self) -> bool {
        !self.version.root(TableKind::Position).root_is_fake
    }

    pub fn has_termlist(&self) -> bool {
        !self.version.root(TableKind::TermList).root_is_fake
    }

    pub fn cursor(&self, kind: TableKind) -> Cursor<'a> {
        Cursor::new(self.data, self.version.root(kind))
    }

    /// User metadata (`\0\xc0` + key in the POSTLIST table).
    pub fn metadata(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let mut k = b"\x00\xc0".to_vec();
        k.extend_from_slice(key.as_bytes());
        Ok(self
            .cursor(TableKind::PostList)
            .get_exact(&k)?
            .map(std::borrow::Cow::into_owned))
    }

    pub fn metadata_string(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .metadata(key)?
            .map(|v| String::from_utf8_lossy(&v).into_owned()))
    }

    /// libzim's `valuesmap` metadata (`title:0;wordcount:1;geo.position:2`).
    pub fn valuesmap(&self) -> Result<BTreeMap<String, u32>> {
        let mut map = BTreeMap::new();
        if let Some(s) = self.metadata_string("valuesmap")? {
            for pair in s.split(';') {
                if let Some((name, slot)) = pair.split_once(':')
                    && let Ok(slot) = slot.trim().parse::<u32>()
                {
                    map.insert(name.trim().to_string(), slot);
                }
            }
        }
        Ok(map)
    }

    pub fn value_slot(&self, name: &str) -> Result<Option<u32>> {
        Ok(self.valuesmap()?.get(name).copied())
    }

    /// The posting list of a term, if the term is indexed.
    pub fn postlist(&self, term: &str) -> Result<Option<PostList<'a>>> {
        self.postlist_bytes(term.as_bytes())
    }

    pub fn postlist_bytes(&self, term: &[u8]) -> Result<Option<PostList<'a>>> {
        if term.is_empty() {
            return Err(Error::corrupt(
                "empty term (use doc_lengths for the length list)",
            ));
        }
        PostList::open(self.cursor(TableKind::PostList), term)
    }

    /// The document-length list (a posting list whose `wdf` is the document length).
    pub fn doc_lengths(&self) -> Result<Option<PostList<'a>>> {
        PostList::open(self.cursor(TableKind::PostList), b"")
    }

    pub fn doc_length(&self, did: u32) -> Result<Option<u32>> {
        let Some(mut pl) = self.doc_lengths()? else {
            return Ok(None);
        };
        Ok(if pl.jump_to(did)? {
            Some(pl.wdf())
        } else {
            None
        })
    }

    /// `(term frequency, collection frequency)` of a term, or `None` if absent.
    pub fn term_freqs(&self, term: &str) -> Result<Option<(u32, u64)>> {
        Ok(self
            .postlist(term)?
            .map(|pl| (pl.term_freq(), pl.coll_freq())))
    }

    /// Document data (libzim stores the entry's full path, e.g. `C/Foo`).
    pub fn docdata(&self, did: u32) -> Result<Option<Vec<u8>>> {
        let mut key = Vec::with_capacity(8);
        push_uint_preserving_sort(&mut key, u64::from(did));
        Ok(self
            .cursor(TableKind::DocData)
            .get_exact(&key)?
            .map(std::borrow::Cow::into_owned))
    }

    pub fn docdata_string(&self, did: u32) -> Result<Option<String>> {
        Ok(self
            .docdata(did)?
            .map(|v| String::from_utf8_lossy(&v).into_owned()))
    }

    /// A document's value in `slot` (stored in value chunks of the POSTLIST table). To
    /// read the same slot for many documents use [`GlassDb::value_reader`], which keeps
    /// its place instead of descending from the root every time.
    pub fn value(&self, did: u32, slot: u32) -> Result<Option<Vec<u8>>> {
        Ok(self.value_reader(slot).get(did)?.map(<[u8]>::to_vec))
    }

    /// A reader for one value slot, cheap for documents asked for in roughly increasing
    /// order.
    pub fn value_reader(&self, slot: u32) -> ValueReader<'a> {
        ValueReader::new(self.cursor(TableKind::PostList), slot)
    }

    /// A reader for one term's position lists, cheap for documents asked for in roughly
    /// increasing order.
    pub fn position_reader(&self, term: &str) -> PositionReader<'a> {
        PositionReader::new(self.cursor(TableKind::Position), term)
    }

    pub fn value_string(&self, did: u32, slot: u32) -> Result<Option<String>> {
        Ok(self
            .value(did, slot)?
            .map(|v| String::from_utf8_lossy(&v).into_owned()))
    }

    /// Frequency and bounds of a value slot.
    pub fn value_stats(&self, slot: u32) -> Result<Option<ValueStats>> {
        let mut key = b"\x00\xd0".to_vec();
        let mut v = u64::from(slot);
        while v != 0 {
            key.push(v as u8);
            v >>= 8;
        }
        let Some(tag) = self.cursor(TableKind::PostList).get_exact(&key)? else {
            return Ok(None);
        };
        let mut r = Reader::new(&tag);
        let freq = r.u32()?;
        let lower = r.string()?.to_vec();
        let upper = if r.at_end() {
            lower.clone()
        } else {
            r.remaining().to_vec()
        };
        Ok(Some(ValueStats { freq, lower, upper }))
    }

    /// All indexed terms starting with `prefix`, in byte order, with their statistics.
    pub fn terms(&self, prefix: &[u8]) -> TermIter<'a> {
        TermIter {
            cursor: self.cursor(TableKind::PostList),
            prefix: prefix.to_vec(),
            state: IterState::Start,
        }
    }

    /// The `k` most frequent terms starting with `prefix` (ties broken by byte order),
    /// most frequent first. When the prefix has `k` terms or fewer they are all returned,
    /// in byte order. This is Xapian's `WILDCARD_LIMIT_MOST_FREQUENT` expansion; it
    /// streams the terms through a heap of `k` instead of collecting every term first, so
    /// a one-letter prefix on a large index costs `k` entries of memory, not the whole
    /// vocabulary.
    pub fn top_terms(&self, prefix: &[u8], k: usize) -> Result<Vec<TermEntry>> {
        /// Heap order: the least wanted term is the greatest, so it is the one evicted.
        struct Worst(TermEntry);
        impl Ord for Worst {
            fn cmp(&self, other: &Self) -> Ordering {
                rank(&self.0, &other.0)
            }
        }
        impl PartialOrd for Worst {
            fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
                Some(self.cmp(other))
            }
        }
        impl PartialEq for Worst {
            fn eq(&self, other: &Self) -> bool {
                self.cmp(other) == Ordering::Equal
            }
        }
        impl Eq for Worst {}

        if k == 0 {
            return Ok(Vec::new());
        }
        let mut heap: BinaryHeap<Worst> = BinaryHeap::new();
        let mut seen = 0usize;
        let mut iter = self.terms(prefix);
        while let Some(entry) = iter.step_borrowed()? {
            seen += 1;
            if heap.len() < k {
                heap.push(Worst(entry.into_owned()));
            } else if let Some(mut worst) = heap.peek_mut()
                && rank_parts(
                    entry.term_freq,
                    &entry.term,
                    worst.0.term_freq,
                    &worst.0.term,
                ) == Ordering::Less
            {
                *worst = Worst(entry.into_owned());
            }
        }
        let mut out: Vec<TermEntry> = heap.into_iter().map(|w| w.0).collect();
        if seen <= k {
            out.sort_by(|a, b| a.term.cmp(&b.term));
        } else {
            out.sort_by(rank);
        }
        Ok(out)
    }
}

/// Most frequent first, then byte order.
fn rank(a: &TermEntry, b: &TermEntry) -> Ordering {
    rank_parts(a.term_freq, &a.term, b.term_freq, &b.term)
}

fn rank_parts(a_tf: u32, a_term: &[u8], b_tf: u32, b_term: &[u8]) -> Ordering {
    b_tf.cmp(&a_tf).then_with(|| a_term.cmp(b_term))
}

/// Reads the values of one slot for many documents. Value chunks hold the values of a
/// run of documents; the reader remembers the chunk and the place in it, so asking for
/// documents in increasing order (which is how candidates and tie groups arrive) walks
/// each chunk once and only looks the next chunk up when a document is past the end of
/// the current one. Any order gives the same answers as [`GlassDb::value`]; increasing
/// order is just the cheap one.
#[derive(Debug, Clone)]
pub struct ValueReader<'a> {
    cursor: Cursor<'a>,
    slot: u32,
    /// `\0\xd8` + the slot, followed by the docid when looking a chunk up.
    key: Vec<u8>,
    prefix_len: usize,
    loaded: Option<ValueChunk<'a>>,
}

#[derive(Debug, Clone)]
struct ValueChunk<'a> {
    data: Cow<'a, [u8]>,
    /// Docid of the chunk's first value.
    first_did: u32,
    /// Docid of the value the reader is on, whose bytes are `data[start..end]`.
    cur: u32,
    start: usize,
    end: usize,
}

impl<'a> ValueChunk<'a> {
    fn open(data: Cow<'a, [u8]>, first_did: u32) -> Result<Self> {
        let mut chunk = Self {
            data,
            first_did,
            cur: 0,
            start: 0,
            end: 0,
        };
        chunk.rewind()?;
        Ok(chunk)
    }

    fn current(&self, did: u32) -> Option<&[u8]> {
        (self.cur == did).then(|| &self.data[self.start..self.end])
    }

    fn exhausted(&self) -> bool {
        self.end >= self.data.len()
    }

    /// Go back to the chunk's first value.
    fn rewind(&mut self) -> Result<()> {
        let mut r = Reader::new(&self.data);
        let len = r.string()?.len();
        self.cur = self.first_did;
        self.end = r.pos;
        self.start = r.pos - len;
        Ok(())
    }

    /// Move to the next value of the chunk; `false` at its end.
    fn advance(&mut self) -> Result<bool> {
        if self.end >= self.data.len() {
            return Ok(false);
        }
        let mut r = Reader {
            data: &self.data,
            pos: self.end,
        };
        let delta = r.u32()?;
        let cur = self
            .cur
            .checked_add(delta)
            .and_then(|d| d.checked_add(1))
            .ok_or_else(|| Error::corrupt("docid overflow in value chunk"))?;
        let len = r.string()?.len();
        self.cur = cur;
        self.end = r.pos;
        self.start = r.pos - len;
        Ok(true)
    }
}

impl<'a> ValueReader<'a> {
    fn new(cursor: Cursor<'a>, slot: u32) -> Self {
        let mut key = b"\x00\xd8".to_vec();
        push_uint(&mut key, u64::from(slot));
        let prefix_len = key.len();
        Self {
            cursor,
            slot,
            key,
            prefix_len,
            loaded: None,
        }
    }

    /// The value of `did`, or `None` when the document has no value in this slot.
    pub fn get(&mut self, did: u32) -> Result<Option<&[u8]>> {
        let settled = if let Some(chunk) = self.loaded.as_mut()
            && did >= chunk.first_did
        {
            if did < chunk.cur {
                chunk.rewind()?;
            }
            while chunk.cur < did && chunk.advance()? {}
            // reaching a document at or past `did` inside the chunk settles it: the
            // next chunk starts after that document. Running off the end does not, since
            // `did` may be in a later chunk.
            chunk.cur >= did
        } else {
            false
        };
        if settled {
            return Ok(self.loaded.as_ref().and_then(|c| c.current(did)));
        }
        self.lookup(did)
    }

    /// Find the chunk that would hold `did` (the last one starting at or before it) and
    /// read up to `did` in it.
    fn lookup(&mut self, did: u32) -> Result<Option<&[u8]>> {
        self.key.truncate(self.prefix_len);
        push_uint_preserving_sort(&mut self.key, u64::from(did));
        let exact = self.cursor.seek(&self.key)?;
        if self.cursor.after_end() {
            return Ok(None);
        }
        let first_did = if exact {
            did
        } else {
            let k = self.cursor.key()?;
            if k.len() < 2 || k[0] != 0 || k[1] != 0xd8 {
                return Ok(None);
            }
            let mut r = Reader { data: k, pos: 2 };
            if r.u32()? != self.slot {
                return Ok(None);
            }
            let fd = u32::try_from(r.uint_preserving_sort()?)
                .map_err(|_| Error::corrupt("bad value chunk key"))?;
            if !r.at_end() {
                return Err(Error::corrupt("bad value chunk key"));
            }
            fd
        };
        if let Some(chunk) = self.loaded.as_ref()
            && chunk.first_did == first_did
            && chunk.exhausted()
            && did > chunk.cur
        {
            // The seek landed back on the chunk we already walked to its end: no chunk
            // starts in `(first_did, did]`, so `did` is absent in the gap or tail.
            return Ok(None);
        }
        let mut chunk = ValueChunk::open(self.cursor.tag()?, first_did)?;
        while chunk.cur < did && chunk.advance()? {}
        self.loaded = Some(chunk);
        Ok(self.loaded.as_ref().and_then(|c| c.current(did)))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IterState {
    Start,
    Positioned,
    Done,
}

/// Iterator returned by [`GlassDb::terms`].
#[derive(Debug, Clone)]
pub struct TermIter<'a> {
    cursor: Cursor<'a>,
    prefix: Vec<u8>,
    state: IterState,
}

struct BorrowedTerm<'a> {
    term: Cow<'a, [u8]>,
    term_freq: u32,
    coll_freq: u64,
}

impl BorrowedTerm<'_> {
    fn into_owned(self) -> TermEntry {
        TermEntry {
            term: self.term.into_owned(),
            term_freq: self.term_freq,
            coll_freq: self.coll_freq,
        }
    }
}

impl<'a> TermIter<'a> {
    /// The cursor is on the entry after a term's first chunk. When that is one of the
    /// term's own continuation chunks (`term`, a NUL, then a docid), jump straight to
    /// the first entry after all of them instead of stepping over each chunk, which for
    /// a frequent term is hundreds of entries. Continuation keys sort below
    /// `term` + `\0\xff` (a docid never starts with `0xff`) and every other term sorts
    /// above it, so the jump never skips a term. Returns `false` at the end of the table.
    fn skip_continuations(&mut self, term: &[u8]) -> Result<bool> {
        // a term holding a NUL is escaped in its key; keep the plain stepping for those
        if term.contains(&0) || term.len() + 2 > MAX_KEY_LEN {
            return Ok(true);
        }
        let key = self.cursor.key()?;
        let continuation = key.len() > term.len() + 1
            && key.starts_with(term)
            && key[term.len()] == 0
            && key[term.len() + 1] != 0xff;
        if !continuation {
            return Ok(true);
        }
        let mut bound = [0u8; MAX_KEY_LEN];
        bound[..term.len()].copy_from_slice(term);
        bound[term.len()] = 0;
        bound[term.len() + 1] = 0xff;
        let bound = &bound[..term.len() + 2];
        // the last entry at or below the bound is a continuation chunk (or the bound
        // itself, a term that starts with this one and a NUL); step off it unless exact
        if self.cursor.seek(bound)? {
            Ok(true)
        } else {
            self.cursor.next_entry()
        }
    }

    fn step_borrowed(&mut self) -> Result<Option<BorrowedTerm<'a>>> {
        loop {
            match self.state {
                IterState::Done => return Ok(None),
                IterState::Start => {
                    self.state = IterState::Positioned;
                    // any term key is > "\0\xff…" (special keys start with \0); a prefix
                    // key sorts before every key that extends it
                    let start: Cow<'_, [u8]> = if self.prefix.is_empty() {
                        Cow::Borrowed(b"\x00\xff")
                    } else {
                        first_chunk_key(&self.prefix)
                    };
                    self.cursor.find_entry(&start)?;
                    if self.cursor.after_end() {
                        self.state = IterState::Done;
                        return Ok(None);
                    }
                    if self.cursor.key()? < start.as_ref() && !self.cursor.next_entry()? {
                        self.state = IterState::Done;
                        return Ok(None);
                    }
                }
                IterState::Positioned => {
                    if self.cursor.after_end() {
                        self.state = IterState::Done;
                        return Ok(None);
                    }
                    let key = self.cursor.key()?;
                    match parse_key_cow(key)? {
                        Some((term, None)) if !term.is_empty() => {
                            if !term.starts_with(&self.prefix) {
                                self.state = IterState::Done;
                                return Ok(None);
                            }
                            let tag = self.cursor.tag()?;
                            let mut r = Reader::new(&tag);
                            let term_freq = r.u32()?;
                            let coll_freq = r.uint()?;
                            if !self.cursor.next_entry()? || !self.skip_continuations(&term)? {
                                self.state = IterState::Done;
                            }
                            return Ok(Some(BorrowedTerm {
                                term,
                                term_freq,
                                coll_freq,
                            }));
                        }
                        _ => {
                            // special key, doclen list, or a continuation chunk
                            if !self.cursor.next_entry()? {
                                self.state = IterState::Done;
                                return Ok(None);
                            }
                        }
                    }
                }
            }
        }
    }

    fn step(&mut self) -> Result<Option<TermEntry>> {
        Ok(self.step_borrowed()?.map(BorrowedTerm::into_owned))
    }
}

impl Iterator for TermIter<'_> {
    type Item = Result<TermEntry>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.step() {
            Ok(Some(e)) => Some(Ok(e)),
            Ok(None) => None,
            Err(e) => {
                self.state = IterState::Done;
                Some(Err(e))
            }
        }
    }
}
