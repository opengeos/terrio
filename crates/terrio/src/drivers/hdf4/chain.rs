//! Getting a long chain of blocks of data descriptors in few round trips.
//!
//! A file with tens of thousands of chunks has hundreds of these blocks, spread over all of it, and
//! only a block says where the next one is. A source that fetches would take a round trip for each.
//! So here the places of many are guessed, and what holds them is asked for together. The guesses
//! only decide what is fetched early: the directory is still read along the chain itself.
//!
//! What the guesses go by: a block is written right before the first of the elements it lists, and
//! blocks list equally many. A compressed chunk has a small header with a reference number, which
//! mostly goes up by one from chunk to chunk. A few of these headers, from anywhere in the file,
//! tell how many chunks there are up to that place, and so between which of them a block has to be.
//! Where chunks are so large that this takes too many bytes, a few pieces are searched for a block
//! instead, and the chain is followed from all of them at once.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use super::element::{COMPRESSED, HEAD, Record, VDATA};
use super::source::{Result, Source};

/// Chains with fewer blocks left than this are followed one by one.
const MIN_BLOCKS: u64 = 8;
/// The end of a file, where most of what describes it is.
const TAIL: u64 = 1 << 18;
/// How much of a file guesses may ask for: a tenth of it, or this.
const MIN_BUDGET: u64 = 5_000_000;
/// The same where blocks are searched for in long pieces.
const MIN_SCAN_BUDGET: u64 = 9 << 20;
const MAX_SAMPLES: u64 = 128;
/// The most bytes to look for a block in: more of them wait until its place is better known.
const MAX_WINDOW: u64 = 1 << 15;
/// The most chunks that a guess allows for others of a dataset's elements among them.
const MAX_SLACK: u64 = 2;
/// The bytes to look for a block in by the distance of those before it.
const AHEAD: u64 = 1 << 16;
/// How often a search is made longer.
const MAX_SEARCHES: usize = 4;
const MAX_ROUNDS: usize = 1000;
/// Bytes of a compressed element's header with the parameters of the coders that matter here.
const HEADER: u64 = 16;

struct Block {
    next: u64,
    /// The first compressed chunk it lists, and the one after its last.
    chunks: Option<Range<u64>>,
}

struct Chain<'a> {
    src: &'a dyn Source,
    len: u64,
    /// Descriptors in each block, and the bytes of one.
    count: u16,
    size: u64,
    blocks: BTreeMap<u64, Block>,
    /// The places that known blocks lead to and that aren't known yet. A chain can have tens of
    /// thousands of blocks, so no round goes through all of them for these.
    leads: BTreeSet<u64>,
    /// By where a block leads to, where it is.
    before: BTreeMap<u64, u64>,
    /// The places where chunks start, by number.
    marks: BTreeMap<u64, u64>,
    /// Headers with nothing yet to say that they are ones: number, place and unpacked bytes.
    single: Vec<(u64, u64, u32)>,
    /// How many unpacked bytes the chunks have.
    unpacked: BTreeSet<u32>,
    /// The highest reference number in a block.
    top: u64,
    /// The bytes that most likely have the header of a chunk in them. Where chunks are large: by how
    /// much a search goes on.
    piece: u64,
    /// Where chunks are large: pieces as long as from block to block, to find one in each.
    scans: Vec<Range<u64>>,
    scanned: bool,
    searches: usize,
}

/// Asks the source for the blocks after the first one, which is at `first`. Returns without an
/// error when there is nothing more to ask, or no use in it.
pub(super) fn prefetch(src: &dyn Source, first: u64) -> Result<()> {
    let len = src.len();
    let Ok(head) = src.read(first, 6) else { return Ok(()) };
    let mut head = Record(&head);
    let (count, next) = (head.u16()?, u64::from(head.u32()?));
    let size = 6 + 12 * u64::from(count);
    let span = next.saturating_sub(first);
    if span == 0 || count < 2 || len.saturating_sub(next) / span < MIN_BLOCKS {
        return Ok(());
    }
    let mut chain = Chain {
        src,
        len,
        count,
        size,
        blocks: BTreeMap::new(),
        leads: BTreeSet::new(),
        before: BTreeMap::new(),
        marks: BTreeMap::new(),
        single: Vec::new(),
        unpacked: BTreeSet::new(),
        top: 0,
        piece: 0,
        scans: Vec::new(),
        scanned: false,
        searches: 0,
    };
    // The start is held already.
    let start = 0..len.min(HEAD);
    let mut at = first;
    while at + size <= start.end && !chain.blocks.contains_key(&at) {
        chain.sure(at);
        let Some(block) = chain.blocks.get(&at) else { break };
        at = block.next;
    }
    chain.learn(&start);
    let mut spare = (len / 10).max(MIN_SCAN_BUDGET);
    let mut asked = Asked(BTreeMap::from([(0, len.min(HEAD))]));
    // First the end, with the next block: it tells how many chunks there are.
    let mut wanted = chain.ahead();
    let tail = len.saturating_sub((span + span / 4).clamp(TAIL, 4 * TAIL));
    wanted.push(tail..len);
    let mut guesses: Vec<Range<u64>> = Vec::new();
    for round in 0..MAX_ROUNDS {
        // The cheapest first, and something is left for when more is known.
        guesses.sort_by_key(|r| (r.end - r.start, r.start));
        let keep = if round > 1 { spare / 2 } else { 0 };
        for guess in guesses.drain(..) {
            let guess = guess.start..guess.end.min(len);
            let bytes = guess.end.saturating_sub(guess.start);
            if bytes + keep <= spare && !asked.has(&guess) {
                spare -= bytes;
                wanted.push(guess);
            }
        }
        wanted.iter_mut().for_each(|r| r.end = r.end.min(len));
        wanted.retain(|r| r.start < r.end && !asked.has(r));
        let Some(first) = wanted.first() else { break };
        src.prepare(&wanted)?;
        let leads: Vec<u64> = chain.ahead().iter().map(|r| r.start).collect();
        if !src.holds(first) {
            // What was asked for is not kept, so guesses would only cost more.
            break;
        }
        leads.iter().for_each(|&at| chain.sure(at));
        wanted.iter().for_each(|r| chain.learn(r));
        wanted.iter().for_each(|r| asked.add(r));
        wanted = chain.ahead();
        if round == 0 {
            guesses = chain.samples(span, spare);
            if !chain.scanned {
                spare = spare.min((len / 10).max(MIN_BUDGET));
            }
        } else {
            guesses = chain.guesses(&asked);
        }
    }
    Ok(())
}

impl Chain<'_> {
    /// The bytes of a range, if reading them takes no request.
    fn held(&self, range: &Range<u64>) -> Option<std::borrow::Cow<'_, [u8]>> {
        let len = usize::try_from(range.end - range.start).ok()?;
        if self.src.holds(range) { self.src.read(range.start, len).ok() } else { None }
    }

    /// Notes the block at a place that a known one leads to.
    fn sure(&mut self, at: u64) {
        if let Some(bytes) = self.held(&(at..at + self.size)).map(|b| b.into_owned())
            && bytes.starts_with(&self.count.to_be_bytes())
        {
            self.block(at, &bytes, true);
        }
    }

    /// Looks for blocks and for headers of chunks.
    fn learn(&mut self, range: &Range<u64>) {
        let Some(bytes) = self.held(range).map(|b| b.into_owned()) else { return };
        let count = self.count.to_be_bytes();
        let mut before: Option<(u64, u64)> = None;
        for (at, start) in (range.start..).zip(0..bytes.len()) {
            let rest = bytes.get(start..).unwrap_or_default();
            if rest.starts_with(&count) {
                self.block(at, rest, false);
            }
            let Some((chunk, unpacked)) = header(rest) else { continue };
            // Two in a row aren't there by accident, and neither is another for as many bytes.
            if let Some((place, last)) = before
                && last + 1 == chunk
            {
                self.unpacked.insert(unpacked);
                self.marks.extend([(last, place), (chunk, at)]);
            } else {
                self.single.push((chunk, at, unpacked));
            }
            before = Some((at, chunk));
        }
        let unpacked = &self.unpacked;
        self.marks.extend(self.single.extract_if(.., |s| unpacked.contains(&s.2)).map(|s| (s.0, s.1)));
    }

    /// Notes the block at a place, if there is one. A place that a known block leads to is `sure`.
    fn block(&mut self, at: u64, bytes: &[u8], sure: bool) {
        let Some(list) = bytes.get(6..self.size as usize) else { return };
        let next = Record(bytes.get(2..).unwrap_or_default()).u32().map_or(0, u64::from);
        if next != 0 && (next <= at || next >= self.len) {
            return;
        }
        let mut list = Record(list);
        let (mut chunks, mut marks, mut top): (Option<Range<u64>>, _, _) = (None, Vec::new(), self.top);
        for n in 0..self.count {
            let (Ok((tag, reference)), Ok(place), Ok(_)) = (list.id(), list.u32(), list.u32()) else { return };
            // Its first element follows it, unless that has been written again since. This also
            // tells a block from other bytes.
            if n == 0 && !sure && u64::from(place) != at + self.size {
                return;
            }
            if matches!(tag, COMPRESSED | VDATA) {
                top = top.max(reference.into());
            }
            if tag == COMPRESSED {
                let chunk = u64::from(reference);
                chunks = Some(chunks.map_or(chunk, |c| c.start)..chunk + 1);
                marks.push((chunk, u64::from(place).saturating_sub(HEADER)));
            }
        }
        self.marks.extend(marks);
        self.top = top;
        self.blocks.insert(at, Block { next, chunks });
        self.leads.remove(&at);
        if next != 0 {
            self.before.insert(next, at);
            if !self.blocks.contains_key(&next) {
                self.leads.insert(next);
            }
        }
    }

    /// The blocks that known ones lead to.
    fn ahead(&self) -> Vec<Range<u64>> {
        self.leads.iter().map(|&at| at..at + self.size).collect()
    }

    /// Pieces from all over the file, to know about where which chunks are. `span` is the length of
    /// the first block with its elements.
    fn samples(&mut self, span: u64, spare: u64) -> Vec<Range<u64>> {
        // What the known blocks lead to in the part that is held.
        let end = self.len.saturating_sub(TAIL);
        let start = self.blocks.range(..HEAD).next_back().map_or(0, |(at, block)| block.next.max(*at));
        // A chunk has two elements. The first blocks can be much shorter than the others.
        let known = self.blocks.keys().next_back().is_some_and(|at| *at >= end);
        let span = if known && self.top > 0 { self.len / (2 * self.top / u64::from(self.count)).max(1) } else { span }.max(self.size);
        let left = end.saturating_sub(start) / span;
        if left < MIN_BLOCKS {
            return Vec::new();
        }
        self.piece = (span / u64::from(self.count) * 5).max(1 << 12);
        let scan = self.piece * left > spare;
        // No more than fit side by side: those that overlap would use up what may be asked for.
        let (samples, piece) =
            if scan { ((spare / 8 * 7 / span).min(left), span + self.size) } else { ((left / 2).clamp(4, MAX_SAMPLES), self.piece) };
        // The chain from the start goes on as well.
        let step = (end - start) / (samples + 1);
        let places = (1..=samples).map(|n| start + n * step).map(|at| at..at + piece);
        if scan {
            self.scanned = true;
            self.piece = span / 2;
            self.scans = places.collect();
            return self.scans.clone();
        }
        places.collect()
    }

    /// Pieces of the file that have other blocks in them.
    fn guesses(&mut self, asked: &Asked) -> Vec<Range<u64>> {
        if !self.scans.is_empty() {
            // Where there was none the search goes on, for a few times.
            let (blocks, longer) = (&self.blocks, self.piece);
            self.scans.retain(|r| blocks.range(r.clone()).next().is_none());
            self.scans.iter_mut().for_each(|r| *r = r.end.saturating_sub(self.size)..r.end + longer);
            self.searches += 1;
            if self.searches > MAX_SEARCHES {
                self.scans.clear();
            }
            return self.scans.iter().cloned().chain(self.next_but_one()).collect();
        }
        if self.scanned {
            return self.next_but_one();
        }
        let mut out = Vec::new();
        // Numbers only help where they go up.
        let mut marks: Vec<(u64, u64)> = Vec::new();
        for (&chunk, &place) in &self.marks {
            if marks.last().is_none_or(|m| m.1 < place) {
                marks.push((chunk, place));
            }
        }
        let each = u64::from(self.count) / 2;
        // Blocks with the chunks they have, and at the end of all chunks what comes after them.
        let mut known: Vec<(u64, Option<u64>, Range<u64>)> =
            self.blocks.iter().filter_map(|(&at, b)| Some((at, Some(b.next), b.chunks.clone()?))).collect();
        if let Some(&(chunk, place)) = marks.last()
            && known.last().is_some_and(|k| k.2.end <= chunk)
        {
            known.push((place + 1, None, chunk + 1..chunk + 1));
        }
        for ((_, next, before), (at, known, after)) in known.iter().zip(known.iter().skip(1)) {
            if next.is_none_or(|next| next >= *at) || after.start <= before.end {
                continue;
            }
            // Between them are some full blocks. Where a dataset ends one lists other things too, so
            // that it has fewer chunks: such ends are taken to be spread evenly.
            let chunks = after.start - before.end;
            // The end of all chunks can be anywhere in a block, so there it is only counted from the start.
            let blocks = chunks.div_ceil(each);
            let fewer = if known.is_some() { blocks * each - chunks } else { 0 };
            let slack = (fewer / 2).min(MAX_SLACK);
            for n in 1..blocks {
                let chunk = before.end + n * each - fewer * n / blocks;
                // No block has more chunks than a full one, so counting from both sides gives the
                // first and the last that it can start with. That is for where there was none.
                let last = before.end + n * each;
                let first = last - fewer;
                let tries = [(chunk.saturating_sub(slack), chunk + slack), (first.saturating_sub(1), last + 1)];
                let window = tries.into_iter().find_map(|(first, last)| {
                    let (from, to) = (place(&marks, first)?, place(&marks, last)?);
                    asked.rest(from.0.saturating_sub(from.1)..to.0 + to.1 + self.size, self.size)
                });
                let Some(window) = window else { continue };
                if window.end - window.start <= MAX_WINDOW + self.size {
                    out.push(window);
                } else if self.piece > 0 {
                    // Too much to get, so first the headers near its middle.
                    let middle = window.start + (window.end - window.start) / 2;
                    out.push(middle.saturating_sub(self.piece / 2)..middle + self.piece / 2);
                }
            }
        }
        out
    }

    /// Where blocks are about equally far apart, the places after the next ones.
    fn next_but_one(&self) -> Vec<Range<u64>> {
        let steps = self.leads.iter().filter_map(|lead| {
            let last = self.before.get(lead)?;
            let (one, two) = (last - self.before.get(last)?, lead - last);
            (one.abs_diff(two) <= AHEAD / 2).then(|| lead + two)
        });
        steps.map(|at| at.saturating_sub(AHEAD / 2)..at + AHEAD / 2 + self.size).collect()
    }
}

/// What has been asked for: ranges by their start, none of which touch.
struct Asked(BTreeMap<u64, u64>);

impl Asked {
    fn has(&self, range: &Range<u64>) -> bool {
        self.0.range(..=range.start).next_back().is_some_and(|(_, end)| *end >= range.end)
    }

    /// A range without what has been asked for at its ends, but with room for what starts there.
    fn rest(&self, mut range: Range<u64>, room: u64) -> Option<Range<u64>> {
        if let Some((_, &end)) = self.0.range(..=range.start).next_back() {
            range.start = range.start.max(end.saturating_sub(room));
        }
        if let Some((&start, &end)) = self.0.range(..=range.end).next_back()
            && end >= range.end
        {
            range.end = range.end.min(start + room);
        }
        (range.start < range.end && !self.has(&range)).then_some(range)
    }

    fn add(&mut self, range: &Range<u64>) {
        let Range { mut start, mut end } = range.clone();
        while let Some((&from, &to)) = self.0.range(..=end).next_back().filter(|(_, to)| **to >= start) {
            (start, end) = (start.min(from), end.max(to));
            self.0.remove(&from);
        }
        self.0.insert(start, end);
    }
}

/// The reference number and the unpacked bytes in the header of a compressed chunk, if there is one
/// at the start.
fn header(bytes: &[u8]) -> Option<(u64, u32)> {
    match bytes {
        &[0, 3, 0, 0, a, b, c, d, high, low, 0, 0, 0, 0..=7, ..] if [a, b, c, d] != [0; 4] => {
            Some((u16::from_be_bytes([high, low]).into(), u32::from_be_bytes([a, b, c, d])))
        }
        _ => None,
    }
}

/// About where a chunk starts, and how far off that can be, from the nearest ones on both sides.
fn place(marks: &[(u64, u64)], chunk: u64) -> Option<(u64, u64)> {
    let n = marks.partition_point(|m| m.0 < chunk);
    let (&(low, from), &(high, to)) = (marks.get(n.checked_sub(1)?)?, marks.get(n)?);
    let share = |n: u64| (to - from) / (high - low).max(1) * n;
    let nearest = share((chunk - low).min(high - chunk));
    Some((from + share(chunk - low), 512 + nearest / 16))
}
