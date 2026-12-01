//! CPython-compatible, allocation-bounded Unix `fnmatch` patterns for File search.

use crate::original_file_path_policy::unix_path_codepoints;
use anyhow::{Context, Result, bail, ensure};
use std::{mem::size_of, sync::Arc};
use tobkiri_canon::{AllocationBudget, AllocationKind, AllocationRequest};

const RANGE_MARKER: u32 = 0x11_0000;
const REMOVED_MARKER: u32 = 0x11_0001;

/// A compiled case-sensitive Unix shell pattern used by the original File search.
///
/// Pattern tokens and class ranges retain a budget reservation for their whole
/// lifetime. Unix path bytes are decoded with Python's surrogateescape mapping
/// when matched, so malformed UTF-8 filename bytes remain individually matchable.
pub(crate) struct OriginalFileSearchPattern {
    tokens: Vec<Token>,
    ranges: Vec<CodepointRange>,
    _reservation: PatternReservation,
}

#[derive(Clone, Copy)]
enum Token {
    Literal(u32),
    Any,
    Star,
    Never,
    Class {
        range_start: usize,
        range_len: usize,
        negated: bool,
        matches_all: bool,
    },
}

#[derive(Clone, Copy)]
struct CodepointRange {
    first: u32,
    last: u32,
}

#[derive(Clone, Copy)]
struct Chunk {
    start: usize,
    end: usize,
}

struct AtomNode {
    value: u32,
    previous: Option<usize>,
    next: Option<usize>,
}

struct PatternReservation {
    budget: Arc<dyn AllocationBudget>,
    bytes: u64,
}

impl PatternReservation {
    fn new(
        budget: &Arc<dyn AllocationBudget>,
        bytes: usize,
        elements: usize,
        work: usize,
    ) -> Result<Self> {
        let bytes = u64::try_from(bytes).context("pattern allocation size overflow")?;
        budget.reserve(AllocationRequest {
            kind: AllocationKind::Temporary,
            bytes,
            elements: u64::try_from(elements).context("pattern element count overflow")?,
            depth: 0,
            work: u64::try_from(work).context("pattern work count overflow")?,
        })?;
        Ok(Self {
            budget: budget.clone(),
            bytes,
        })
    }

    fn cover_additional(&mut self, bytes: usize) -> Result<()> {
        let bytes = u64::try_from(bytes).context("pattern allocation size overflow")?;
        if bytes <= self.bytes {
            return Ok(());
        }
        let additional = bytes - self.bytes;
        self.budget.reserve(AllocationRequest {
            kind: AllocationKind::Temporary,
            bytes: additional,
            elements: 0,
            depth: 0,
            work: 0,
        })?;
        self.bytes = bytes;
        Ok(())
    }

    fn retain(&mut self, bytes: usize) -> Result<()> {
        let bytes = u64::try_from(bytes).context("pattern allocation size overflow")?;
        ensure!(bytes <= self.bytes, "pattern reservation is undersized");
        self.budget.release(self.bytes - bytes);
        self.bytes = bytes;
        Ok(())
    }
}

impl Drop for PatternReservation {
    fn drop(&mut self) {
        self.budget.release(self.bytes);
    }
}

impl OriginalFileSearchPattern {
    /// Compile a Python 3.13 Unix `fnmatch` pattern and retain its owned storage.
    pub(crate) fn compile(pattern: &str, budget: &Arc<dyn AllocationBudget>) -> Result<Self> {
        let point_count = pattern.chars().count();
        let maximum_bytes = reservation_bound(point_count)?;
        let maximum_elements = point_count
            .checked_mul(7)
            .context("pattern element count overflow")?;
        let compile_work = point_count
            .checked_mul(16)
            .context("pattern work count overflow")?;
        let mut reservation =
            PatternReservation::new(budget, maximum_bytes, maximum_elements, compile_work)?;
        let (tokens, ranges) = compile_tokens(pattern, point_count)?;
        let retained_bytes = vector_bytes(tokens.capacity(), size_of::<Token>())?
            .checked_add(vector_bytes(
                ranges.capacity(),
                size_of::<CodepointRange>(),
            )?)
            .context("pattern allocation size overflow")?;
        reservation.cover_additional(retained_bytes)?;
        reservation.retain(retained_bytes)?;
        Ok(Self {
            tokens,
            ranges,
            _reservation: reservation,
        })
    }

    /// Match one raw Unix path using case-sensitive Python `fnmatch` semantics.
    ///
    /// `before_step` receives the number of bounded matcher operations about to
    /// run. Callers use it to charge work and check cancellation and deadlines.
    pub(crate) fn matches(
        &self,
        path: &[u8],
        mut before_step: impl FnMut(usize) -> Result<()>,
    ) -> Result<bool> {
        before_step(path.len())?;
        let mut path_cursor = unix_path_codepoints(path).peekable();
        let mut token_index = 0;
        let mut star_checkpoint = None;

        loop {
            before_step(1)?;
            if token_index == self.tokens.len() {
                if path_cursor.peek().is_none() {
                    return Ok(true);
                }
                if !extend_star(
                    &mut star_checkpoint,
                    &mut path_cursor,
                    &mut token_index,
                    &mut before_step,
                )? {
                    return Ok(false);
                }
                continue;
            }

            let token = self.tokens[token_index];
            if matches!(token, Token::Star) {
                token_index += 1;
                while matches!(self.tokens.get(token_index), Some(Token::Star)) {
                    token_index += 1;
                }
                star_checkpoint = Some((token_index, path_cursor.clone()));
                continue;
            }

            let Some(&point) = path_cursor.peek() else {
                if !extend_star(
                    &mut star_checkpoint,
                    &mut path_cursor,
                    &mut token_index,
                    &mut before_step,
                )? {
                    return Ok(false);
                }
                continue;
            };

            if self.token_matches(token, point, &mut before_step)? {
                path_cursor.next();
                token_index += 1;
                continue;
            }

            if !extend_star(
                &mut star_checkpoint,
                &mut path_cursor,
                &mut token_index,
                &mut before_step,
            )? {
                return Ok(false);
            }
        }
    }

    fn token_matches(
        &self,
        token: Token,
        point: u32,
        before_step: &mut impl FnMut(usize) -> Result<()>,
    ) -> Result<bool> {
        match token {
            Token::Literal(expected) => Ok(point == expected),
            Token::Any => Ok(true),
            Token::Star => Ok(true),
            Token::Never => Ok(false),
            Token::Class {
                range_start,
                range_len,
                negated,
                matches_all,
            } => {
                if matches_all {
                    return Ok(true);
                }
                let end = range_start
                    .checked_add(range_len)
                    .context("compiled class range overflow")?;
                let ranges = self
                    .ranges
                    .get(range_start..end)
                    .context("compiled class ranges are invalid")?;
                let mut included = false;
                for range in ranges {
                    before_step(1)?;
                    if (range.first..=range.last).contains(&point) {
                        included = true;
                        break;
                    }
                }
                Ok(if negated { !included } else { included })
            }
        }
    }
}

fn extend_star<I>(
    checkpoint: &mut Option<(usize, std::iter::Peekable<I>)>,
    path_cursor: &mut std::iter::Peekable<I>,
    token_index: &mut usize,
    before_step: &mut impl FnMut(usize) -> Result<()>,
) -> Result<bool>
where
    I: Iterator<Item = u32> + Clone,
{
    let Some((star_token, star_cursor)) = checkpoint.as_mut() else {
        return Ok(false);
    };
    before_step(1)?;
    if star_cursor.next().is_none() {
        return Ok(false);
    }
    *path_cursor = star_cursor.clone();
    *token_index = *star_token;
    Ok(true)
}

fn compile_tokens(pattern: &str, point_count: usize) -> Result<(Vec<Token>, Vec<CodepointRange>)> {
    let mut points = Vec::new();
    points
        .try_reserve_exact(point_count)
        .context("could not allocate pattern codepoints")?;
    ensure!(
        points.capacity() == point_count,
        "unsupported pattern codepoint allocator capacity"
    );
    points.extend(pattern.chars().map(u32::from));

    let mut tokens = Vec::new();
    tokens
        .try_reserve_exact(point_count)
        .context("could not allocate pattern tokens")?;
    ensure!(
        tokens.capacity() == point_count,
        "unsupported pattern token allocator capacity"
    );
    let mut ranges = Vec::new();
    ranges
        .try_reserve_exact(point_count)
        .context("could not allocate pattern ranges")?;
    ensure!(
        ranges.capacity() == point_count,
        "unsupported pattern range allocator capacity"
    );

    let mut chunks = Vec::new();
    chunks
        .try_reserve_exact(point_count)
        .context("could not allocate class chunks")?;
    ensure!(
        chunks.capacity() == point_count,
        "unsupported class chunk allocator capacity"
    );
    let atom_capacity = point_count
        .checked_mul(2)
        .context("class atom count overflow")?;
    let mut atoms = Vec::new();
    atoms
        .try_reserve_exact(atom_capacity)
        .context("could not allocate class atoms")?;
    ensure!(
        atoms.capacity() == atom_capacity,
        "unsupported class atom allocator capacity"
    );
    let mut markers = Vec::new();
    markers
        .try_reserve_exact(point_count)
        .context("could not allocate class range markers")?;
    ensure!(
        markers.capacity() == point_count,
        "unsupported class marker allocator capacity"
    );
    let mut class_work = ClassWork {
        chunks,
        atoms,
        markers,
    };

    let mut index = 0;
    while index < points.len() {
        match points[index] {
            value if value == u32::from('*') => {
                if !matches!(tokens.last(), Some(Token::Star)) {
                    tokens.push(Token::Star);
                }
                index += 1;
            }
            value if value == u32::from('?') => {
                tokens.push(Token::Any);
                index += 1;
            }
            value if value == u32::from('[') => {
                let Some(close) = class_close(&points, index) else {
                    tokens.push(Token::Literal(value));
                    index += 1;
                    continue;
                };
                tokens.push(compile_class(
                    &points,
                    index + 1,
                    close,
                    &mut ranges,
                    &mut class_work,
                )?);
                index = close + 1;
            }
            value => {
                tokens.push(Token::Literal(value));
                index += 1;
            }
        }
    }

    Ok((tokens, ranges))
}

struct ClassWork {
    chunks: Vec<Chunk>,
    atoms: Vec<AtomNode>,
    markers: Vec<usize>,
}

fn class_close(points: &[u32], opening: usize) -> Option<usize> {
    let mut cursor = opening + 1;
    if points.get(cursor) == Some(&u32::from('!')) {
        cursor += 1;
    }
    if points.get(cursor) == Some(&u32::from(']')) {
        cursor += 1;
    }
    while cursor < points.len() && points[cursor] != u32::from(']') {
        cursor += 1;
    }
    (cursor < points.len()).then_some(cursor)
}

fn compile_class(
    points: &[u32],
    content_start: usize,
    close: usize,
    ranges: &mut Vec<CodepointRange>,
    work: &mut ClassWork,
) -> Result<Token> {
    let original_range_start = ranges.len();
    if content_start == close {
        return Ok(Token::Never);
    }
    let has_dash = points[content_start..close].contains(&u32::from('-'));
    if !has_dash {
        if close - content_start == 1 && points[content_start] == u32::from('!') {
            return Ok(Token::Class {
                range_start: original_range_start,
                range_len: 0,
                negated: false,
                matches_all: true,
            });
        }
        let negated = points[content_start] == u32::from('!');
        let start = content_start + usize::from(negated);
        for &point in &points[start..close] {
            ranges.push(CodepointRange {
                first: point,
                last: point,
            });
        }
        return Ok(Token::Class {
            range_start: original_range_start,
            range_len: ranges.len() - original_range_start,
            negated,
            matches_all: false,
        });
    }

    build_class_atoms(points, content_start, close, work)?;
    normalize_reversed_ranges(work)?;
    let Some(mut current) = work
        .atoms
        .iter()
        .position(|node| node.value != REMOVED_MARKER && node.previous.is_none())
    else {
        return Ok(Token::Never);
    };

    // CPython checks the transformed `stuff == '!'` case before making it a
    // negated class. This makes `[!]` match any one codepoint.
    if current != usize::MAX
        && work.atoms[current].value == u32::from('!')
        && work.atoms[current].next.is_none()
    {
        return Ok(Token::Class {
            range_start: original_range_start,
            range_len: 0,
            negated: false,
            matches_all: true,
        });
    }

    let negated = current != usize::MAX && work.atoms[current].value == u32::from('!');
    if negated {
        current = work.atoms[current].next.unwrap_or(usize::MAX);
    }
    if current == usize::MAX {
        return Ok(Token::Never);
    }

    while current != usize::MAX {
        let node = work
            .atoms
            .get(current)
            .context("compiled class atom is missing")?;
        let first = atom_codepoint(node.value);
        let Some(range_marker) = node.next else {
            ranges.push(singleton(first));
            break;
        };
        if work.atoms[range_marker].value != RANGE_MARKER {
            ranges.push(singleton(first));
            current = range_marker;
            continue;
        }
        let Some(end_node) = work.atoms[range_marker].next else {
            // re._parser treats a terminal '-' as a literal after the prior
            // item, matching its special `that == ']'` handling.
            ranges.push(singleton(first));
            ranges.push(singleton(u32::from('-')));
            break;
        };
        let last = atom_codepoint(work.atoms[end_node].value);
        ensure!(
            last >= first,
            "Python fnmatch pattern contains an invalid character range",
        );
        ranges.push(CodepointRange { first, last });
        current = work.atoms[end_node].next.unwrap_or(usize::MAX);
    }

    Ok(Token::Class {
        range_start: original_range_start,
        range_len: ranges.len() - original_range_start,
        negated,
        matches_all: false,
    })
}

fn build_class_atoms(
    points: &[u32],
    content_start: usize,
    close: usize,
    work: &mut ClassWork,
) -> Result<()> {
    work.chunks.clear();
    work.atoms.clear();
    work.markers.clear();
    let negated = points[content_start] == u32::from('!');
    let mut chunk_start = content_start;
    let mut search_from = content_start + if negated { 2 } else { 1 };
    while search_from < close {
        let dash = points[search_from..close]
            .iter()
            .position(|&point| point == u32::from('-'))
            .map(|offset| search_from + offset);
        let Some(dash) = dash else {
            break;
        };
        work.chunks.push(Chunk {
            start: chunk_start,
            end: dash,
        });
        chunk_start = dash + 1;
        search_from = dash + 3;
    }
    if chunk_start < close {
        work.chunks.push(Chunk {
            start: chunk_start,
            end: close,
        });
    } else {
        let last = work
            .chunks
            .last_mut()
            .context("Python fnmatch class ended with an empty chunk")?;
        last.end += 1;
    }

    let mut previous = None;
    for chunk in &work.chunks {
        if let Some(previous_atom) = previous {
            let marker = work.atoms.len();
            append_atom(&mut work.atoms, marker, RANGE_MARKER, Some(previous_atom));
            work.markers.push(marker);
            previous = Some(marker);
        }
        for &point in &points[chunk.start..chunk.end] {
            let atom = work.atoms.len();
            append_atom(&mut work.atoms, atom, point, previous);
            previous = Some(atom);
        }
    }
    Ok(())
}

fn append_atom(atoms: &mut Vec<AtomNode>, index: usize, value: u32, previous: Option<usize>) {
    atoms.push(AtomNode {
        value,
        previous,
        next: None,
    });
    if let Some(previous) = previous {
        atoms[previous].next = Some(index);
    }
}

fn normalize_reversed_ranges(work: &mut ClassWork) -> Result<()> {
    for &marker in work.markers.iter().rev() {
        let Some(previous) = work.atoms[marker].previous else {
            bail!("Python fnmatch class contains an empty range");
        };
        let Some(next) = work.atoms[marker].next else {
            bail!("Python fnmatch class contains an empty range");
        };
        ensure!(
            work.atoms[previous].value != RANGE_MARKER && work.atoms[next].value != RANGE_MARKER,
            "Python fnmatch class contains an empty range",
        );
        if work.atoms[previous].value <= work.atoms[next].value {
            continue;
        }

        let before = work.atoms[previous].previous;
        let after = work.atoms[next].next;
        if let Some(before) = before {
            work.atoms[before].next = after;
        }
        if let Some(after) = after {
            work.atoms[after].previous = before;
        }
        work.atoms[previous].value = REMOVED_MARKER;
        work.atoms[previous].previous = None;
        work.atoms[previous].next = None;
        work.atoms[marker].value = REMOVED_MARKER;
        work.atoms[marker].previous = None;
        work.atoms[marker].next = None;
        work.atoms[next].value = REMOVED_MARKER;
        work.atoms[next].previous = None;
        work.atoms[next].next = None;
    }
    Ok(())
}

fn atom_codepoint(value: u32) -> u32 {
    if value == RANGE_MARKER {
        u32::from('-')
    } else {
        value
    }
}

fn singleton(point: u32) -> CodepointRange {
    CodepointRange {
        first: point,
        last: point,
    }
}

fn reservation_bound(point_count: usize) -> Result<usize> {
    let persistent_per_point = size_of::<Token>()
        .checked_add(size_of::<CodepointRange>())
        .context("pattern allocation size overflow")?;
    let scratch_per_point = size_of::<u32>()
        .checked_add(size_of::<Chunk>())
        .and_then(|bytes| bytes.checked_add(size_of::<usize>()))
        .and_then(|bytes| bytes.checked_add(size_of::<AtomNode>().checked_mul(2)?))
        .context("pattern allocation size overflow")?;
    point_count
        .checked_mul(
            persistent_per_point
                .checked_add(scratch_per_point)
                .context("pattern allocation size overflow")?,
        )
        .context("pattern allocation size overflow")
}

fn vector_bytes(capacity: usize, element_size: usize) -> Result<usize> {
    capacity
        .checked_mul(element_size)
        .context("pattern allocation size overflow")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use tobkiri_canon::AllocationError;

    #[derive(Default)]
    struct TestBudget(AtomicU64);

    impl AllocationBudget for TestBudget {
        fn reserve(&self, request: AllocationRequest) -> std::result::Result<(), AllocationError> {
            self.0
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |used| {
                    used.checked_add(request.bytes)
                        .filter(|total| *total <= 8 * 1024 * 1024)
                })
                .map(|_| ())
                .map_err(|_| AllocationError::Limit)
        }

        fn release(&self, bytes: u64) {
            assert!(self.0.fetch_sub(bytes, Ordering::SeqCst) >= bytes);
        }
    }

    fn matches(pattern: &str, path: &[u8]) -> Result<bool> {
        let counter = Arc::new(TestBudget::default());
        let budget: Arc<dyn AllocationBudget> = counter.clone();
        let compiled = OriginalFileSearchPattern::compile(pattern, &budget)?;
        let result = compiled.matches(path, |_| Ok(()))?;
        drop(compiled);
        assert_eq!(counter.0.load(Ordering::SeqCst), 0);
        Ok(result)
    }

    #[test]
    fn python_fnmatch_matches_unix_path_codepoints_and_wildcards() -> Result<()> {
        for (pattern, path, expected) in [
            ("*.txt", b"folder/name.txt".as_slice(), true),
            ("a?c", b"a\nc", true),
            ("A", b"a", false),
            (r"Unix\Name", b"Unix\\Name", true),
            ("?", "😀".as_bytes(), true),
            ("??", "😀".as_bytes(), false),
            ("?", b"\xff", true),
            ("[!a]", b"\xff", true),
        ] {
            assert_eq!(matches(pattern, path)?, expected, "{pattern:?} vs {path:?}");
        }
        Ok(())
    }

    #[test]
    fn python_fnmatch_class_edges_follow_translate_semantics() -> Result<()> {
        for (pattern, path, expected) in [
            ("[abc]", b"b".as_slice(), true),
            ("[!a]", b"a", false),
            ("[!a]", b"/", true),
            ("[]]", b"]", true),
            ("[!]]", b"]", false),
            ("[!]]", b"x", true),
            ("[[]", b"[", true),
            ("[", b"[", true),
            ("[abc", b"[abc", true),
            ("[]", b"]", false),
            ("[!]", b"[!]", true),
            ("[!]", b"\n", false),
            ("[z-a]", b"z", false),
            ("[a--b]", b"b", true),
            ("[a--b]", b"a", false),
            ("[a---b]", b"-", true),
            ("[a-b-c]", b"-", true),
            ("[a-b-c]", b"c", true),
            ("[--a]", b"0", true),
            ("[α-ω]", "β".as_bytes(), true),
            (r"[\]", b"\\", true),
        ] {
            assert_eq!(matches(pattern, path)?, expected, "{pattern:?} vs {path:?}");
        }
        Ok(())
    }
}
