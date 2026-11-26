//! Turning a document into pieces that are worth storing separately.
//!
//! A chunker is easy to write and easy to get wrong in ways that only show up as bad
//! retrieval, so the decisions here are stated rather than left in the code.
//!
//! ## Why paragraphs first
//!
//! Splitting every `target_chars` characters is one line of code and it cuts sentences in
//! half. Half a sentence embeds to a direction that is *near* the right one and reliably
//! loses to a whole sentence about something else, so the symptom is not "retrieval broke"
//! but "retrieval is mediocre", which is much harder to notice. Paragraphs are the
//! author's own statement about what belongs together; using them costs nothing and needs
//! no model.
//!
//! ## Why there is a ladder rather than a rule
//!
//! Real documents contain a 6,000-character paragraph, a log line with no spaces, and a
//! minified blob. Each of those defeats the level above it, so splitting degrades one step
//! at a time — paragraph, sentence, word, and finally a hard cut at a character boundary —
//! and every chunk records the weakest level it reached ([`Boundary`]). That record is the
//! point: `Boundary::Hard` in an ingest report means the text was cut somewhere
//! meaningless, and knowing that is the difference between "retrieval is poor on this
//! document" and "retrieval is poor".
//!
//! The two descents have deliberately different triggers, because the levels are not
//! equally worth reaching for. A sentence longer than the *target* descends to words:
//! words are a real unit, and a 700-character chunk against a 900-character target is
//! seven times too big for no reason. A word only descends when it exceeds the *hard cap*:
//! the level below a word is arbitrary characters, so cutting a 300-character URL into
//! three pieces is worse than one oversized-but-intact unit.
//!
//! ## Why chunks overlap
//!
//! A fact that straddles a boundary is otherwise in neither chunk: the first half embeds
//! without its conclusion, the second without its subject. The overlap is snapped to a
//! word boundary, so a chunk never begins mid-word — leading fragments are noise in the
//! embedding and look like a bug in any quoted answer.
//!
//! ## What this does not do
//!
//! No language detection, no semantic segmentation, no model. Everything here is
//! deterministic and runs in microseconds, which is what makes it testable and what makes
//! ingestion work on a machine with nothing installed. Two known limits, stated because
//! they are invisible otherwise: text without spaces (CJK, minified data) skips the word
//! level and lands on `Boundary::Hard`, and abbreviations like `e.g. ` are treated as
//! sentence ends. Both cost a slightly worse split; neither loses text.

use scg_core::MAX_CHUNK_CHARS;

/// Default characters per chunk.
///
/// Around a paragraph and a half of prose. Small enough that a chunk is about one thing —
/// which is what makes a cosine score mean anything — and large enough to carry the
/// sentence that gives a fact its subject. Chunks of 3,000 characters retrieve reliably
/// and answer vaguely, because everything is in every chunk.
pub const DEFAULT_TARGET_CHARS: usize = 900;

/// Default overlap between consecutive chunks.
pub const DEFAULT_OVERLAP_CHARS: usize = 150;

/// Below this, a trailing piece is merged back into the chunk before it.
///
/// A 20-character final chunk is a retrieval hazard rather than a small chunk: cosine
/// similarity is scale-free, so a chunk containing one phrase matches that phrase almost
/// perfectly and outranks the paragraph that actually explains it.
pub const DEFAULT_MIN_CHARS: usize = 120;

/// Floor on `target_chars`, so a flag cannot produce chunks too small to carry a sentence.
const MIN_TARGET: usize = 64;

/// Floor on `max_chars`.
const MIN_MAX: usize = 128;

/// Widest separator inserted between two units (`"\n\n"`).
///
/// Reserved out of the unit budget so that `overlap + separator + unit` cannot exceed
/// `max_chars`. Without it the bound is off by two, and being two over the cap means
/// [`scg_core::MemoryChunk::new`] clips the tail — text lost with nothing reporting it.
const SEPARATOR_CHARS: usize = 2;

/// How a chunk's end was chosen. Ordered worst-last, so the weakest boundary inside a
/// chunk is the `max` of its parts.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Default,
    serde::Serialize,
    serde::Deserialize,
)]
pub enum Boundary {
    /// A blank line. The author's own division.
    #[default]
    Paragraph,
    /// Sentence-terminating punctuation, or a single newline inside a paragraph.
    Sentence,
    /// Whitespace between words. Reached by a sentence longer than the target.
    Word,
    /// A character boundary and nothing more. Reached by a run of text with no whitespace
    /// in it — a URL, a log line, minified data, or a script that does not use spaces. The
    /// text is intact; the split is meaningless.
    Hard,
}

impl Boundary {
    pub fn as_str(self) -> &'static str {
        match self {
            Boundary::Paragraph => "paragraph",
            Boundary::Sentence => "sentence",
            Boundary::Word => "word",
            Boundary::Hard => "hard",
        }
    }
}

impl std::fmt::Display for Boundary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkConfig {
    /// Preferred size. Chunks land near this, not on it.
    pub target_chars: usize,
    /// Hard cap on an emitted chunk. Never above [`MAX_CHUNK_CHARS`], because
    /// [`scg_core::MemoryChunk::new`] clips at that width.
    pub max_chars: usize,
    /// Characters of the previous chunk repeated at the start of the next.
    pub overlap_chars: usize,
    /// A trailing piece shorter than this is merged back rather than emitted.
    pub min_chars: usize,
}

impl Default for ChunkConfig {
    fn default() -> Self {
        ChunkConfig {
            target_chars: DEFAULT_TARGET_CHARS,
            max_chars: MAX_CHUNK_CHARS,
            overlap_chars: DEFAULT_OVERLAP_CHARS,
            min_chars: DEFAULT_MIN_CHARS,
        }
    }
}

impl ChunkConfig {
    /// Clamp the fields into a set that can actually terminate.
    ///
    /// Clamped rather than validated because this is reached from a command-line flag, and
    /// the failure modes are not "slightly odd chunks": an overlap at or above the target
    /// makes every chunk begin where the last one began, so the chunker either loops or
    /// re-emits the same text forever. Every relationship the packer depends on is
    /// established here, once, so nothing downstream has to re-check it.
    pub fn normalized(&self) -> ChunkConfig {
        let max_chars = self.max_chars.clamp(MIN_MAX, MAX_CHUNK_CHARS);
        let target_chars = self.target_chars.clamp(MIN_TARGET, max_chars);
        // Half the target, at most: past that, each chunk is mostly a copy of the one
        // before it, which inflates the corpus and makes every centroid an average of
        // near-duplicates.
        let overlap_chars = self.overlap_chars.min(target_chars / 2);
        ChunkConfig {
            target_chars,
            max_chars,
            overlap_chars,
            // A minimum above the target would merge every chunk into its predecessor
            // until one exceeded `max_chars`.
            min_chars: self.min_chars.min(target_chars),
        }
    }

    /// The largest single indivisible piece that may be appended to a chunk already
    /// holding an overlap. Keeps `overlap + separator + piece <= max_chars`, which is what
    /// makes the clip in `MemoryChunk::new` unreachable.
    fn unit_cap(&self) -> usize {
        self.max_chars
            .saturating_sub(self.overlap_chars + SEPARATOR_CHARS)
            .max(1)
    }
}

/// One piece of a document, before it has been embedded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextChunk {
    /// Position in the document. Becomes the chunk id's ordinal, so it is dense and
    /// starts at zero — a citation of `report.md#3` should be the fourth chunk.
    pub ordinal: usize,
    pub text: String,
    /// The weakest boundary used anywhere inside this chunk.
    pub boundary: Boundary,
    /// Characters carried over from the previous chunk. Zero for the first.
    pub overlap: usize,
}

impl TextChunk {
    pub fn chars(&self) -> usize {
        self.text.chars().count()
    }
}

/// A piece of a document at or below the unit cap, ready to be packed into a chunk.
struct Unit {
    text: String,
    chars: usize,
    boundary: Boundary,
    /// True when this came from the same paragraph as the unit before it, which decides
    /// whether it is rejoined with a space or a blank line. Getting this wrong turns a
    /// split paragraph into a run of one-sentence paragraphs, which shows up in every
    /// quoted answer.
    continues: bool,
}

/// Split a document into chunks.
///
/// Never panics and never loses text: every non-whitespace character of the input appears
/// in at least one chunk. Returns empty only for input that is empty or entirely
/// whitespace.
pub fn chunk_document(text: &str, cfg: &ChunkConfig) -> Vec<TextChunk> {
    let cfg = cfg.normalized();
    let normalized = normalize_newlines(text);
    let units = split_units(&normalized, &cfg);
    pack(units, &cfg)
}

/// `\r\n` and lone `\r` both become `\n`.
///
/// Done once, up front, rather than handled at every point that looks at a newline. A CRLF
/// document otherwise leaves a stray `\r` at the end of every line, which is a distinct
/// token to the embedder and a visible artifact in quoted output.
fn normalize_newlines(text: &str) -> String {
    if !text.contains('\r') {
        // The common case, and copying a whole document to change nothing in it is worth
        // avoiding when documents are the payload.
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(c);
        }
    }
    out
}

/// Paragraphs, then the ladder down for any paragraph that is too long.
fn split_units(text: &str, cfg: &ChunkConfig) -> Vec<Unit> {
    let cap = cfg.unit_cap();
    let soft = cfg.target_chars.min(cap);
    let mut units = Vec::new();

    for paragraph in paragraphs(text) {
        let chars = paragraph.chars().count();
        if chars <= soft {
            units.push(Unit {
                text: paragraph.to_string(),
                chars,
                boundary: Boundary::Paragraph,
                continues: false,
            });
            continue;
        }
        // Too long to be one unit: descend. Only the first piece starts a new paragraph;
        // the rest are continuations of this one.
        let mut first = true;
        for mut unit in split_paragraph(paragraph, soft, cap) {
            unit.continues = !first;
            first = false;
            units.push(unit);
        }
    }
    units
}

/// Split on blank lines, dropping the empties.
fn paragraphs(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    for block in text.split("\n\n") {
        let block = block.trim();
        if !block.is_empty() {
            out.push(block);
        }
    }
    out
}

/// Sentences, packed to `soft`. A sentence longer than `soft` descends to words.
fn split_paragraph(paragraph: &str, soft: usize, cap: usize) -> Vec<Unit> {
    let mut out = Vec::new();
    let mut buf = String::new();
    let mut buf_chars = 0usize;

    for sentence in sentences(paragraph) {
        let n = sentence.chars().count();

        if n > soft {
            // Words are a real unit, so a long sentence is worth taking apart rather than
            // emitting at seven times the target.
            flush(&mut out, &mut buf, &mut buf_chars, Boundary::Sentence);
            out.extend(split_sentence(sentence, soft, cap));
            continue;
        }
        // `+ 1` for the space that will rejoin them.
        if buf_chars > 0 && buf_chars + 1 + n > soft {
            flush(&mut out, &mut buf, &mut buf_chars, Boundary::Sentence);
        }
        if buf_chars > 0 {
            buf.push(' ');
            buf_chars += 1;
        }
        buf.push_str(sentence);
        buf_chars += n;
    }
    flush(&mut out, &mut buf, &mut buf_chars, Boundary::Sentence);
    out
}

/// Words, packed to `soft`. A word above `cap` — and only above `cap` — is cut at a
/// character boundary.
fn split_sentence(sentence: &str, soft: usize, cap: usize) -> Vec<Unit> {
    let mut out = Vec::new();
    let mut buf = String::new();
    let mut buf_chars = 0usize;

    for word in sentence.split_whitespace() {
        let n = word.chars().count();

        if n > cap {
            flush(&mut out, &mut buf, &mut buf_chars, Boundary::Word);
            for piece in hard_split(word, cap) {
                let chars = piece.chars().count();
                out.push(Unit {
                    text: piece,
                    chars,
                    boundary: Boundary::Hard,
                    continues: true,
                });
            }
            continue;
        }
        if buf_chars > 0 && buf_chars + 1 + n > soft {
            flush(&mut out, &mut buf, &mut buf_chars, Boundary::Word);
        }
        if buf_chars > 0 {
            buf.push(' ');
            buf_chars += 1;
        }
        buf.push_str(word);
        buf_chars += n;
    }
    flush(&mut out, &mut buf, &mut buf_chars, Boundary::Word);
    out
}

/// Cut every `cap` characters. The floor of the ladder.
///
/// By character, never by byte: `&s[..cap]` panics the moment `cap` lands inside a
/// multi-byte sequence, and a document containing an em-dash is entirely ordinary. So the
/// obvious implementation is a panic on valid input, reached without a single `unwrap`.
fn hard_split(s: &str, cap: usize) -> Vec<String> {
    let cap = cap.max(1);
    let mut out = Vec::new();
    let mut piece = String::new();
    let mut n = 0usize;
    for c in s.chars() {
        piece.push(c);
        n += 1;
        if n == cap {
            out.push(std::mem::take(&mut piece));
            n = 0;
        }
    }
    if !piece.is_empty() {
        out.push(piece);
    }
    out
}

/// Move `buf` into `out` as a unit, if it holds anything.
fn flush(out: &mut Vec<Unit>, buf: &mut String, buf_chars: &mut usize, level: Boundary) {
    if *buf_chars == 0 {
        return;
    }
    out.push(Unit {
        text: std::mem::take(buf),
        chars: *buf_chars,
        boundary: level,
        // Corrected by `split_units` for the first piece of a paragraph.
        continues: true,
    });
    *buf_chars = 0;
}

/// Sentence ends inside one paragraph.
///
/// Two kinds of terminator, because one rule does not cover both scripts in use. Latin
/// punctuation only ends a sentence when whitespace or the end of the text follows it —
/// otherwise `127.0.0.1` is four sentences and `report.md` is two. CJK punctuation is
/// unambiguous and ends a sentence unconditionally, which matters because CJK text has no
/// spaces for the "followed by whitespace" rule to find.
///
/// A single newline inside a paragraph also ends a sentence: a bulleted list or a table
/// has no blank lines between its rows, and packing them back into one run loses the only
/// structure they had.
fn sentences(paragraph: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut chars = paragraph.char_indices().peekable();

    while let Some((i, c)) = chars.next() {
        let unconditional = matches!(c, '。' | '！' | '？' | '\n');
        let latin = matches!(c, '.' | '!' | '?' | '…');
        if !unconditional && !latin {
            continue;
        }
        let breaks = unconditional
            || match chars.peek() {
                Some((_, next)) => next.is_whitespace(),
                None => true,
            };
        if !breaks {
            continue;
        }
        let end = i + c.len_utf8();
        // `get`, not `[..]`. Both indices are char boundaries by construction, so this is
        // always `Some` — and written so that being wrong about that costs an empty
        // sentence rather than a panic in the middle of ingesting someone's document.
        if let Some(piece) = paragraph.get(start..end) {
            let piece = piece.trim();
            if !piece.is_empty() {
                out.push(piece);
            }
        }
        start = end;
    }
    if let Some(tail) = paragraph.get(start..) {
        let tail = tail.trim();
        if !tail.is_empty() {
            out.push(tail);
        }
    }
    // A paragraph with no terminator at all is one sentence, not zero.
    if out.is_empty() {
        let whole = paragraph.trim();
        if !whole.is_empty() {
            out.push(whole);
        }
    }
    out
}

/// Pack units into chunks of about `target_chars`, with overlap.
fn pack(units: Vec<Unit>, cfg: &ChunkConfig) -> Vec<TextChunk> {
    let mut chunks: Vec<TextChunk> = Vec::new();
    let mut buf = String::new();
    let mut buf_chars = 0usize;
    let mut overlap_chars = 0usize;
    let mut boundary = Boundary::Paragraph;
    // The termination guarantee. A unit at exactly `target_chars` added to a buffer holding
    // an overlap exceeds the target, so a flush condition of "the buffer is non-empty"
    // would emit the overlap alone, re-seed it from itself, and never consume a unit.
    // Requiring a unit in the buffer makes every iteration consume one.
    let mut units_in_buf = 0usize;

    for unit in units {
        let sep = if unit.continues { " " } else { "\n\n" };
        let sep_chars = sep.chars().count();

        if units_in_buf > 0 && buf_chars + sep_chars + unit.chars > cfg.target_chars {
            let ordinal = chunks.len();
            chunks.push(TextChunk {
                ordinal,
                text: std::mem::take(&mut buf),
                boundary,
                overlap: overlap_chars,
            });
            // Seeded from the chunk just emitted, including that chunk's own overlap.
            // Taking the tail of the whole chunk is what makes the overlap a sliding
            // window rather than a window on the last unit.
            buf = overlap_tail(&chunks, cfg.overlap_chars);
            buf_chars = buf.chars().count();
            overlap_chars = buf_chars;
            boundary = Boundary::Paragraph;
            units_in_buf = 0;
        }

        if buf_chars > 0 {
            buf.push_str(sep);
            buf_chars += sep_chars;
        }
        buf.push_str(&unit.text);
        buf_chars += unit.chars;
        boundary = boundary.max(unit.boundary);
        units_in_buf += 1;
    }

    if units_in_buf > 0 {
        // A short tail is merged back rather than emitted, unless the merge would breach
        // the hard cap: an over-cap chunk is silently clipped by `MemoryChunk::new`, and
        // losing text is worse than a small chunk.
        let short = buf_chars < cfg.min_chars;
        let merged_fits = chunks
            .last()
            .map(|last| last.chars() + SEPARATOR_CHARS + buf_chars <= cfg.max_chars)
            .unwrap_or(false);

        if short && merged_fits {
            // Only the part that is not already in the previous chunk. Appending the
            // overlap too would repeat a sentence inside one chunk, biasing its embedding
            // toward the repeated part.
            let fresh = strip_prefix_chars(&buf, overlap_chars).to_string();
            if let Some(last) = chunks.last_mut() {
                if !fresh.is_empty() {
                    last.text.push_str("\n\n");
                    last.text.push_str(&fresh);
                    last.boundary = last.boundary.max(boundary);
                }
            }
        } else {
            let ordinal = chunks.len();
            chunks.push(TextChunk {
                ordinal,
                text: buf,
                boundary,
                overlap: overlap_chars,
            });
        }
    }

    chunks
}

/// Drop the first `n` characters. By character, so a multi-byte overlap does not panic.
fn strip_prefix_chars(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((idx, _)) => s.get(idx..).unwrap_or("").trim_start(),
        // Fewer than `n` characters: all of it was overlap.
        None => "",
    }
}

/// The last `want` characters of the most recent chunk, snapped forward to a word start.
///
/// Snapped forward, not backward: starting a chunk with `ackback fees apply` gives the
/// embedder a token that appears nowhere in the language and reads, in any quoted answer,
/// as a truncation bug. Snapping backward would instead grow the overlap past its budget,
/// and the budget is what keeps a chunk inside `max_chars`.
fn overlap_tail(chunks: &[TextChunk], want: usize) -> String {
    if want == 0 {
        return String::new();
    }
    let Some(last) = chunks.last() else {
        return String::new();
    };
    let total = last.chars();
    if total == 0 {
        return String::new();
    }
    let skip = total.saturating_sub(want);
    let tail = match last.text.char_indices().nth(skip) {
        Some((idx, _)) => last.text.get(idx..).unwrap_or(""),
        None => last.text.as_str(),
    };
    // Nothing to snap when the tail is the whole chunk: it already starts at a word.
    if skip == 0 {
        return tail.trim().to_string();
    }
    match tail.find(char::is_whitespace) {
        Some(idx) => tail.get(idx..).unwrap_or("").trim().to_string(),
        // No whitespace anywhere in the tail — one long token. Dropping the overlap beats
        // starting the next chunk in the middle of it.
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Target and overlap, with the default hard cap.
    fn cfg(target: usize, overlap: usize) -> ChunkConfig {
        ChunkConfig {
            target_chars: target,
            max_chars: MAX_CHUNK_CHARS,
            overlap_chars: overlap,
            min_chars: 0,
        }
    }

    /// Target, overlap, and a tight hard cap — the only way to reach `Boundary::Hard`,
    /// since a word is only cut when it exceeds the cap.
    fn capped(target: usize, overlap: usize, max: usize) -> ChunkConfig {
        ChunkConfig {
            target_chars: target,
            max_chars: max,
            overlap_chars: overlap,
            min_chars: 0,
        }
    }

    fn paragraph_of(words: usize, word: &str) -> String {
        (0..words).map(|_| word).collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn empty_input_produces_no_chunks() {
        assert!(chunk_document("", &ChunkConfig::default()).is_empty());
        assert!(chunk_document("   \n\n  \t\n ", &ChunkConfig::default()).is_empty());
    }

    #[test]
    fn a_short_document_is_one_chunk_with_no_overlap() {
        let out = chunk_document("A single short paragraph.", &ChunkConfig::default());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].text, "A single short paragraph.");
        assert_eq!(out[0].overlap, 0);
        assert_eq!(out[0].ordinal, 0);
        assert_eq!(out[0].boundary, Boundary::Paragraph);
    }

    #[test]
    fn paragraphs_are_kept_whole_when_they_fit() {
        let doc = "First paragraph here.\n\nSecond paragraph here.";
        let out = chunk_document(doc, &cfg(200, 0));
        assert_eq!(out.len(), 1);
        // Rejoined as paragraphs, not flattened into one run.
        assert!(out[0].text.contains("\n\n"), "{:?}", out[0].text);
    }

    #[test]
    fn a_boundary_falls_between_paragraphs_rather_than_inside_one() {
        let a = paragraph_of(10, "alpha");
        let b = paragraph_of(10, "bravo");
        let out = chunk_document(&format!("{a}\n\n{b}"), &cfg(80, 0));
        assert_eq!(out.len(), 2, "{out:#?}");
        assert_eq!(out[0].text, a);
        assert_eq!(out[1].text, b);
        assert!(out.iter().all(|c| c.boundary == Boundary::Paragraph));
    }

    #[test]
    fn ordinals_are_dense_and_start_at_zero() {
        // A citation of `doc#3` has to be the fourth chunk.
        let doc = (0..6)
            .map(|i| paragraph_of(12, &format!("w{i}")))
            .collect::<Vec<_>>()
            .join("\n\n");
        let out = chunk_document(&doc, &cfg(70, 10));
        assert!(out.len() > 3, "{}", out.len());
        for (i, c) in out.iter().enumerate() {
            assert_eq!(c.ordinal, i);
        }
    }

    #[test]
    fn an_oversized_paragraph_is_split_on_sentences() {
        let doc = "One sentence here. Two sentences here. Three sentences here. \
                   Four sentences here. Five sentences here.";
        let out = chunk_document(doc, &cfg(64, 0));
        assert!(out.len() > 1, "{out:#?}");
        assert!(
            out.iter().all(|c| c.boundary == Boundary::Sentence),
            "{out:#?}"
        );
        // Every chunk ends at a terminator, i.e. no sentence was cut.
        for c in &out {
            assert!(c.text.trim_end().ends_with('.'), "{:?}", c.text);
        }
    }

    #[test]
    fn a_decimal_or_a_filename_is_not_a_sentence_end() {
        // `127.0.0.1` as four sentences, and `report.md` as two, is the classic failure.
        let s = sentences("Connect to 127.0.0.1 and read report.md now.");
        assert_eq!(s, vec!["Connect to 127.0.0.1 and read report.md now."]);
    }

    #[test]
    fn a_line_in_a_list_ends_a_sentence() {
        // A bulleted list has no blank lines, and packing it into one run loses the only
        // structure it had.
        let s = sentences("- alpha\n- bravo\n- charlie");
        assert_eq!(s, vec!["- alpha", "- bravo", "- charlie"]);
    }

    #[test]
    fn cjk_punctuation_ends_a_sentence_without_needing_a_space() {
        // The "followed by whitespace" rule finds nothing in text with no spaces.
        let s = sentences("最初の文です。次の文です。");
        assert_eq!(s, vec!["最初の文です。", "次の文です。"]);
    }

    #[test]
    fn a_sentence_longer_than_the_target_is_split_on_words() {
        let doc = paragraph_of(60, "chargeback");
        let out = chunk_document(&doc, &cfg(100, 0));
        assert!(out.len() > 1, "{}", out.len());
        assert!(out.iter().all(|c| c.boundary == Boundary::Word), "{out:#?}");
        // No word was cut.
        for c in &out {
            assert!(
                c.text.split_whitespace().all(|w| w == "chargeback"),
                "{:?}",
                c.text
            );
        }
    }

    #[test]
    fn a_long_word_stays_whole_while_it_is_under_the_cap() {
        // The level below a word is arbitrary characters, so an intact 200-character URL
        // beats two meaningless halves even though it overshoots the target.
        let url = format!("https://example.test/{}", "a".repeat(180));
        let out = chunk_document(&url, &cfg(100, 0));
        assert_eq!(out.len(), 1, "{out:#?}");
        assert_eq!(out[0].text, url);
        assert_ne!(out[0].boundary, Boundary::Hard);
    }

    #[test]
    fn a_token_over_the_cap_degrades_to_a_hard_cut_and_says_so() {
        // A minified blob. The text survives; the split is meaningless, and the report has
        // to be able to say so.
        let blob: String = std::iter::repeat('x').take(500).collect();
        let out = chunk_document(&blob, &capped(100, 0, 128));
        assert!(out.len() > 1, "{}", out.len());
        assert!(out.iter().any(|c| c.boundary == Boundary::Hard), "{out:#?}");
        let rebuilt: String = out.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(rebuilt, blob);
    }

    #[test]
    fn a_hard_cut_lands_on_a_char_boundary() {
        // Byte slicing panics here: multi-byte characters, no whitespace anywhere.
        let blob: String = std::iter::repeat('日').take(300).collect();
        let out = chunk_document(&blob, &capped(64, 0, 128));
        assert!(out.len() > 1);
        let rebuilt: String = out.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(rebuilt.chars().count(), 300);
        assert_eq!(rebuilt, blob);
    }

    #[test]
    fn no_chunk_exceeds_the_hard_cap() {
        // The invariant that keeps `MemoryChunk::new`'s clip unreachable, checked with an
        // overlap large enough to matter: the bound is overlap + separator + unit.
        let doc = paragraph_of(4_000, "settlement");
        let config = ChunkConfig {
            target_chars: 900,
            max_chars: 1_000,
            overlap_chars: 400,
            min_chars: 120,
        }
        .normalized();
        let out = chunk_document(&doc, &config);
        assert!(out.len() > 40, "{}", out.len());
        for c in &out {
            assert!(c.chars() <= config.max_chars, "{} chars", c.chars());
        }
    }

    #[test]
    fn overlap_repeats_the_tail_and_never_starts_mid_word() {
        let doc = (0..12)
            .map(|i| format!("Sentence number {i} of the document."))
            .collect::<Vec<_>>()
            .join(" ");
        let out = chunk_document(&doc, &cfg(90, 30));
        assert!(out.len() > 2, "{out:#?}");
        let words: Vec<&str> = doc.split_whitespace().collect();
        for c in out.iter().skip(1) {
            assert!(c.overlap > 0, "{:?}", c.text);
            // A leading fragment reads as a truncation bug in every quoted answer.
            let first = c.text.split_whitespace().next().unwrap_or("");
            assert!(
                words.contains(&first),
                "chunk starts with the fragment {first:?}"
            );
        }
    }

    #[test]
    fn overlap_is_capped_at_half_the_target_so_chunking_terminates() {
        // An overlap at or above the target makes every chunk start where the last one
        // started: the chunker either loops or re-emits the same text forever.
        let c = ChunkConfig {
            target_chars: 100,
            max_chars: 400,
            overlap_chars: 900,
            min_chars: 0,
        }
        .normalized();
        assert_eq!(c.overlap_chars, 50);

        let doc = paragraph_of(200, "recurring");
        let out = chunk_document(&doc, &c);
        assert!(out.len() > 2 && out.len() < 200, "{}", out.len());
    }

    #[test]
    fn a_unit_at_exactly_the_target_still_makes_progress() {
        // The specific loop this guards: the buffer holds an overlap, the next unit is
        // exactly `target_chars`, so the flush condition fires without the buffer ever
        // having consumed a unit. Eight paragraphs must give eight chunks, not hang.
        let paragraph: String = "alpha bravo charlie delta echo foxtrot golf hotel"
            .chars()
            .take(40)
            .collect();
        assert_eq!(paragraph.chars().count(), 40);
        let doc = (0..8)
            .map(|_| paragraph.clone())
            .collect::<Vec<_>>()
            .join("\n\n");
        let out = chunk_document(&doc, &cfg(40, 20));
        assert_eq!(out.len(), 8, "{out:#?}");
        // And the overlap is real, not zero — otherwise the loop is not exercised.
        assert!(out[1].overlap > 0, "{out:#?}");
    }

    #[test]
    fn a_short_tail_is_merged_back_rather_than_left_alone() {
        // A 21-character final chunk outranks the paragraph that explains it, because
        // cosine similarity is scale-free.
        let doc = format!(
            "{}\n\nA short closing note.",
            paragraph_of(17, "settlement")
        );
        let out = chunk_document(
            &doc,
            &ChunkConfig {
                target_chars: 200,
                max_chars: 4_000,
                overlap_chars: 0,
                min_chars: 120,
            },
        );
        assert_eq!(out.len(), 1, "{out:#?}");
        assert!(out[0].text.ends_with("closing note."), "{:?}", out[0].text);
    }

    #[test]
    fn a_short_tail_is_kept_when_merging_would_breach_the_cap() {
        // Same document, same target; only the cap differs. Losing text to a silent clip
        // is worse than an undersized chunk.
        let doc = format!(
            "{}\n\nA short closing note.",
            paragraph_of(17, "settlement")
        );
        let out = chunk_document(
            &doc,
            &ChunkConfig {
                target_chars: 200,
                max_chars: 200,
                overlap_chars: 0,
                min_chars: 120,
            },
        );
        assert_eq!(out.len(), 2, "{out:#?}");
        assert!(out[1].text.contains("closing note."), "{:?}", out[1].text);
        for c in &out {
            assert!(c.chars() <= 200, "{} chars", c.chars());
        }
    }

    #[test]
    fn crlf_leaves_no_stray_carriage_returns() {
        let doc = "First line.\r\nSecond line.\r\n\r\nSecond paragraph.\r";
        let out = chunk_document(doc, &ChunkConfig::default());
        assert_eq!(out.len(), 1, "{out:#?}");
        assert!(!out[0].text.contains('\r'), "{:?}", out[0].text);
        assert!(
            out[0].text.contains("Second paragraph"),
            "{:?}",
            out[0].text
        );
    }

    #[test]
    fn every_word_of_the_input_survives_chunking() {
        // The property that matters most: ingestion must not lose text. Checked on words
        // rather than characters because whitespace is deliberately collapsed at joins.
        let doc = "Alpha bravo charlie.\n\nDelta echo foxtrot golf hotel.\n\n\
                   India juliett kilo lima mike november oscar papa.";
        let out = chunk_document(doc, &cfg(40, 12));
        let seen: Vec<&str> = out.iter().flat_map(|c| c.text.split_whitespace()).collect();
        for word in doc.split_whitespace() {
            assert!(seen.contains(&word), "lost {word:?} in {out:#?}");
        }
    }

    #[test]
    fn the_weakest_boundary_in_a_chunk_is_the_one_reported() {
        // A chunk holding one hard-cut token is not a paragraph-clean chunk, and a report
        // that called it one would be unfalsifiable rather than merely imprecise.
        let blob: String = std::iter::repeat('z').take(150).collect();
        let doc = format!("Short.\n\n{blob}");
        let out = chunk_document(&doc, &capped(200, 100, 200));
        assert_eq!(out.len(), 1, "{out:#?}");
        assert_eq!(out[0].boundary, Boundary::Hard);
        // The clean paragraph is still in there; the boundary is a report, not a filter.
        assert!(out[0].text.starts_with("Short."), "{:?}", out[0].text);
    }

    #[test]
    fn a_degenerate_config_is_clamped_rather_than_trusted() {
        let c = ChunkConfig {
            target_chars: 0,
            max_chars: 0,
            overlap_chars: usize::MAX,
            min_chars: usize::MAX,
        }
        .normalized();
        assert_eq!(c.max_chars, MIN_MAX);
        assert_eq!(c.target_chars, MIN_TARGET);
        assert_eq!(c.overlap_chars, MIN_TARGET / 2);
        assert_eq!(c.min_chars, MIN_TARGET);
        assert!(c.unit_cap() >= 1);
        // And it still terminates and stays inside its cap.
        let out = chunk_document(&paragraph_of(100, "word"), &c);
        assert!(!out.is_empty());
        for chunk in &out {
            assert!(chunk.chars() <= c.max_chars, "{} chars", chunk.chars());
        }
    }

    #[test]
    fn the_cap_can_never_exceed_what_a_memory_chunk_will_hold() {
        let c = ChunkConfig {
            target_chars: 100_000,
            max_chars: 100_000,
            overlap_chars: 0,
            min_chars: 0,
        }
        .normalized();
        assert_eq!(c.max_chars, MAX_CHUNK_CHARS);
        assert_eq!(c.target_chars, MAX_CHUNK_CHARS);
    }
}
