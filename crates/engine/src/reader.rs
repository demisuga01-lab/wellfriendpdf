use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::Read;
#[cfg(unix)]
use std::os::unix::fs::FileExt;
#[cfg(windows)]
use std::os::windows::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use crate::crypto::{
    aes256_gcm_decrypt_pdf_object, compute_encryption_key, decrypt_string,
    derive_v5_file_key_from_owner, derive_v5_file_key_from_user, verify_user_password,
    verify_v5_owner_password, verify_v5_perms, verify_v5_user_password, CryptMethod,
    EncryptionInfo, SecretBytes,
};
use crate::decode_scanner::{find_marker_accelerated, rfind_marker_accelerated};
use crate::error::{Result, WellfriendError};
use crate::object::{PdfDictionary, PdfObject};
use crate::parser::{ParserResolver, PdfParser};
use crate::parser_report::{ParserCategory, ParserDiagnostic, ParserSeverity, ParserSourceMetrics};
use crate::pubsec::{parse_pubsec_encryption_info, recover_pubsec_file_key, PubSecKeyProvider};

const MAX_FALLBACK_XREF_OBJECTS: usize = 200_000;
const STREAMING_INITIAL_TAIL_READ: usize = 64 * 1024;
const STREAMING_TAIL_READ_LIMIT: usize = 16 * 1024 * 1024;
const STREAMING_INITIAL_XREF_READ: usize = 64 * 1024;
const STREAMING_XREF_READ_LIMIT: usize = 64 * 1024 * 1024;
const STREAMING_FULL_READ_FALLBACK_LIMIT: u64 = 128 * 1024 * 1024;
const STREAMING_STREAM_HEADER_READ_LIMIT: usize = 1024 * 1024;
const DEFAULT_OBJECT_STREAM_CACHE_LIMIT: usize = 4096;
/// Estimated heap retained by parsed object streams. With the object bound this
/// keeps whole-document traversals (structure trees, closures) from re-decoding
/// streams, without letting large hostile streams grow the cache unboundedly.
const MAX_CACHED_OBJECT_STREAM_BYTES: usize = 256 * 1024 * 1024;
const MAX_XREF_CHAIN_DEPTH: usize = 256;
/// Cross-reference entries a document may declare: the intake policy's
/// maximum object count (`maxObjects`, 1,000,000). A valid file with more
/// objects than the fallback scan's bound must still open; the scan of a
/// damaged file keeps its own, lower bound.
const MAX_XREF_ENTRIES: usize = 1_000_000;
const MAX_OBJECT_STREAM_OBJECTS: usize = 200_000;
const MAX_OBJECT_STREAM_DECODED_BYTES: usize = 64 * 1024 * 1024;
const MAX_CACHED_OBJECT_STREAM_OBJECTS: usize = 200_000;
const DEFAULT_OBJECT_CACHE_ENTRIES: usize = 4096;
const DEFAULT_OBJECT_CACHE_BYTES: usize = 64 * 1024 * 1024;
const MAX_CACHED_OBJECT_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum XrefEntry {
    Free,
    Uncompressed { offset: usize },
    Compressed { stream_obj: u32, index: u32 },
}

/// Active decryption state for a Standard-Security-Handler encrypted PDF.
///
/// Built once during [`PdfReader::from_bytes_with_password`] after the user
/// password is verified. Every object read through [`PdfReader::get_object`]
/// has its strings and stream bytes decrypted transparently.
#[derive(Clone, Debug)]
pub struct EncryptionContext {
    /// The file-wide encryption key (5 bytes for 40-bit, 16 bytes for 128-bit,
    /// or 32 bytes for V5/AES-256).
    pub file_key: SecretBytes,
    /// True when streams and strings are encrypted with AES-128 (`/CFM /AESV2`).
    pub is_aes: bool,
    /// True when this is a V5 (AES-256) document. For V5 the file key is used
    /// directly for every object — no per-object key derivation.
    pub is_v5: bool,
    /// Crypt filter method for ordinary streams (`/StmF`).
    pub stream_method: CryptMethod,
    /// Crypt filter method for strings (`/StrF`).
    pub string_method: CryptMethod,
    /// Crypt filter method for embedded-file streams (`/EFF`).
    pub embedded_file_method: CryptMethod,
    /// Named crypt filters from `/CF`, used by explicit `/Filter /Crypt`
    /// stream filters.
    pub crypt_filters: HashMap<String, CryptMethod>,
    /// Mirrors `/EncryptMetadata`; when false, `/Type /Metadata` streams are
    /// left as plaintext.
    pub encrypt_metadata: bool,
    /// True only when the Standard security handler accepted the owner
    /// password. Public-key recipients are governed by their recovered
    /// permission mask and therefore leave this false.
    pub authenticated_as_owner: bool,
    /// Permission bits recovered from `/P` or a public-key recipient envelope.
    /// Writers must not discard this authority merely because objects have
    /// been materialized into an unencrypted working revision.
    pub permissions: i32,
}

impl EncryptionContext {
    /// PDF permission bit 4 authorizes changing document contents. Owner
    /// authentication bypasses the user permission mask as defined by the
    /// Standard security handler.
    pub fn permits_content_modification(&self) -> bool {
        self.authenticated_as_owner || (self.permissions & (1 << 3)) != 0
    }
}

/// A parsed object stream as cached: members are shared, never deep-copied
/// on lookup.
type SharedObjectStream = HashMap<u32, (u32, Arc<PdfObject>)>;

struct CachedObject {
    object: Arc<PdfObject>,
    estimated_bytes: usize,
}

/// Revision-local cache for ordinary indirect objects.
///
/// PDF cross-reference tables are designed for random access, but callers often
/// revisit the catalog, page tree, resources, fonts, and shared XObjects many
/// times during parse/edit/render. Reparsing those immutable source ranges on
/// every lookup is unnecessary work. This bounded FIFO cache deliberately does
/// not mutate recency on a read, so the hot path only needs a shared lock.
struct BoundedObjectCache {
    objects: crate::fast_hash::ObjectMap<CachedObject>,
    order: VecDeque<(u32, u16)>,
    max_entries: usize,
    max_bytes: usize,
    total_bytes: usize,
}

#[derive(Debug, Clone, Copy, Default, serde::Serialize)]
pub struct PdfObjectCacheMetrics {
    pub hits: u64,
    pub misses: u64,
    pub entries: usize,
    pub estimated_bytes: usize,
}

impl BoundedObjectCache {
    fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            objects: crate::fast_hash::ObjectMap::default(),
            order: VecDeque::new(),
            max_entries: max_entries.max(1),
            max_bytes: max_bytes.max(1),
            total_bytes: 0,
        }
    }

    fn get(&self, id: &(u32, u16)) -> Option<&Arc<PdfObject>> {
        self.objects.get(id).map(|entry| &entry.object)
    }

    fn insert(&mut self, id: (u32, u16), object: Arc<PdfObject>) {
        let estimated_bytes = estimate_object_heap_bytes(&object, MAX_CACHED_OBJECT_BYTES);
        if estimated_bytes > MAX_CACHED_OBJECT_BYTES || estimated_bytes > self.max_bytes {
            return;
        }
        if let Some(previous) = self.objects.remove(&id) {
            self.total_bytes = self.total_bytes.saturating_sub(previous.estimated_bytes);
            self.order.retain(|cached| *cached != id);
        }
        while self.objects.len() >= self.max_entries
            || self.total_bytes.saturating_add(estimated_bytes) > self.max_bytes
        {
            let Some(victim) = self.order.pop_front() else {
                break;
            };
            if let Some(removed) = self.objects.remove(&victim) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.estimated_bytes);
            }
        }
        self.order.push_back(id);
        self.total_bytes = self.total_bytes.saturating_add(estimated_bytes);
        self.objects.insert(
            id,
            CachedObject {
                object,
                estimated_bytes,
            },
        );
    }
}

fn estimate_object_heap_bytes(object: &PdfObject, stop_after: usize) -> usize {
    let mut bytes = std::mem::size_of::<PdfObject>();
    let mut pending = vec![object];
    while let Some(value) = pending.pop() {
        bytes = bytes.saturating_add(match value {
            PdfObject::Boolean(_)
            | PdfObject::Integer(_)
            | PdfObject::Real(_)
            | PdfObject::Null
            | PdfObject::Reference { .. } => 0,
            PdfObject::String(value) => value.capacity(),
            PdfObject::Name(value) => value.capacity(),
            PdfObject::Array(values) => {
                pending.extend(values.iter());
                values
                    .capacity()
                    .saturating_mul(std::mem::size_of::<PdfObject>())
            }
            PdfObject::Dictionary(dict) => {
                for (key, value) in dict.entries() {
                    bytes = bytes.saturating_add(key.capacity());
                    pending.push(value);
                }
                dict.len().saturating_mul(
                    std::mem::size_of::<String>() + std::mem::size_of::<PdfObject>(),
                )
            }
            PdfObject::Stream { dict, raw } => {
                for (key, value) in dict.entries() {
                    bytes = bytes.saturating_add(key.capacity());
                    pending.push(value);
                }
                raw.capacity().saturating_add(dict.len().saturating_mul(
                    std::mem::size_of::<String>() + std::mem::size_of::<PdfObject>(),
                ))
            }
        });
        if bytes > stop_after {
            break;
        }
    }
    bytes
}

struct BoundedObjectStreamCache {
    streams: HashMap<u32, (SharedObjectStream, usize)>,
    order: VecDeque<u32>,
    max_streams: usize,
    total_objects: usize,
    max_objects: usize,
    total_bytes: usize,
    max_bytes: usize,
}

impl BoundedObjectStreamCache {
    fn new(max_streams: usize) -> Self {
        Self {
            streams: HashMap::new(),
            order: VecDeque::new(),
            max_streams: max_streams.max(1),
            total_objects: 0,
            max_objects: MAX_CACHED_OBJECT_STREAM_OBJECTS,
            total_bytes: 0,
            max_bytes: MAX_CACHED_OBJECT_STREAM_BYTES,
        }
    }

    fn contains_key(&self, stream_obj: &u32) -> bool {
        self.streams.contains_key(stream_obj)
    }

    fn get(&self, stream_obj: &u32) -> Option<&SharedObjectStream> {
        self.streams.get(stream_obj).map(|(objects, _)| objects)
    }

    fn insert(&mut self, stream_obj: u32, objects: SharedObjectStream) {
        if objects.len() > self.max_objects {
            return;
        }
        let mut bytes = objects
            .len()
            .saturating_mul(std::mem::size_of::<u32>() + std::mem::size_of::<(u32, PdfObject)>());
        for (_, object) in objects.values() {
            if bytes > self.max_bytes {
                break;
            }
            bytes = bytes.saturating_add(estimate_object_heap_bytes(object, self.max_bytes));
        }
        if bytes > self.max_bytes {
            return;
        }
        if let Some((previous, previous_bytes)) = self.streams.remove(&stream_obj) {
            self.total_objects = self.total_objects.saturating_sub(previous.len());
            self.total_bytes = self.total_bytes.saturating_sub(previous_bytes);
            self.order.retain(|cached| *cached != stream_obj);
        }
        while self.streams.len() >= self.max_streams
            || self.total_objects.saturating_add(objects.len()) > self.max_objects
            || self.total_bytes.saturating_add(bytes) > self.max_bytes
        {
            let Some(victim) = self.order.pop_front() else {
                break;
            };
            if let Some((removed, removed_bytes)) = self.streams.remove(&victim) {
                self.total_objects = self.total_objects.saturating_sub(removed.len());
                self.total_bytes = self.total_bytes.saturating_sub(removed_bytes);
            }
        }
        self.order.push_back(stream_obj);
        self.total_objects = self.total_objects.saturating_add(objects.len());
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.streams.insert(stream_obj, (objects, bytes));
    }
}

enum PdfSource {
    Memory(Vec<u8>),
    File(SeekableFileSource),
}

struct SeekableFileSource {
    path: PathBuf,
    file: File,
    len: usize,
    raw_cache: OnceLock<Vec<u8>>,
}

pub(crate) struct PdfRangeReader<'a> {
    source: &'a PdfSource,
    offset: usize,
    remaining: usize,
}

impl PdfRangeReader<'_> {
    /// Bytes of the stored (still encoded) stream not yet read.
    pub(crate) fn remaining_len(&self) -> usize {
        self.remaining
    }
}

pub(crate) struct ContentStreamRange<'a> {
    pub dict: PdfDictionary,
    pub reader: PdfRangeReader<'a>,
}

impl PdfSource {
    fn from_path(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = File::open(&path)?;
        let len = file.metadata()?.len();
        let len = usize::try_from(len).map_err(|_| {
            WellfriendError::ResourceLimit("input file is too large for this platform".to_string())
        })?;
        Ok(Self::File(SeekableFileSource {
            path,
            file,
            len,
            raw_cache: OnceLock::new(),
        }))
    }

    fn len(&self) -> usize {
        match self {
            Self::Memory(data) => data.len(),
            Self::File(source) => source.len,
        }
    }

    fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Memory(data) => Some(data),
            Self::File(_) => None,
        }
    }

    fn file_bytes(&self) -> &[u8] {
        match self {
            Self::Memory(data) => data,
            Self::File(source) => source.raw_cache.get_or_init(|| {
                source.read_all().unwrap_or_else(|err| {
                    log::warn!(
                        "could not materialize original file bytes for {}: {}",
                        source.path.display(),
                        err
                    );
                    Vec::new()
                })
            }),
        }
    }

    fn read_prefix(&self, max_len: usize) -> Result<Vec<u8>> {
        self.read_at(0, self.len().min(max_len))
    }

    fn read_tail(&self, max_len: usize) -> Result<Vec<u8>> {
        let len = self.len();
        let read_len = len.min(max_len);
        self.read_at(len - read_len, read_len)
    }

    fn read_from(&self, offset: usize, max_len: usize) -> Result<Vec<u8>> {
        if offset > self.len() {
            return Err(WellfriendError::ParseError(format!(
                "offset {offset} is beyond input length {}",
                self.len()
            )));
        }
        let len = (self.len() - offset).min(max_len);
        self.read_at(offset, len)
    }

    fn read_at(&self, offset: usize, len: usize) -> Result<Vec<u8>> {
        let end = offset
            .checked_add(len)
            .ok_or_else(|| WellfriendError::MalformedPdf("read range overflows".to_string()))?;
        if end > self.len() {
            return Err(WellfriendError::ParseError(format!(
                "read range {offset}..{end} exceeds input length {}",
                self.len()
            )));
        }
        match self {
            Self::Memory(data) => Ok(data[offset..end].to_vec()),
            Self::File(source) => source.read_at(offset, len),
        }
    }
}

impl SeekableFileSource {
    fn read_at(&self, offset: usize, len: usize) -> Result<Vec<u8>> {
        let mut out = vec![0u8; len];
        read_exact_at(&self.file, &mut out, offset as u64)?;
        Ok(out)
    }

    fn read_all(&self) -> Result<Vec<u8>> {
        self.read_at(0, self.len)
    }
}

/// XXH64 (non-cryptographic, ~10 GB/s): content identity for cache binding,
/// where a SHA-256 of a large file would dominate a one-page render.
pub(crate) fn xxh64(bytes: &[u8], seed: u64) -> u64 {
    const P1: u64 = 0x9E37_79B1_85EB_CA87;
    const P2: u64 = 0xC2B2_AE3D_27D4_EB4F;
    const P3: u64 = 0x1656_67B1_9E37_79F9;
    const P4: u64 = 0x85EB_CA77_C2B2_AE63;
    const P5: u64 = 0x27D4_EB2F_1656_67C5;
    fn round(acc: u64, input: u64) -> u64 {
        acc.wrapping_add(input.wrapping_mul(P2))
            .rotate_left(31)
            .wrapping_mul(P1)
    }
    fn merge(acc: u64, value: u64) -> u64 {
        (acc ^ round(0, value)).wrapping_mul(P1).wrapping_add(P4)
    }
    fn u64_at(bytes: &[u8], at: usize) -> u64 {
        u64::from_le_bytes(bytes[at..at + 8].try_into().expect("8-byte lane"))
    }
    let len = bytes.len();
    let mut at = 0usize;
    let mut hash = if len >= 32 {
        let mut lanes = [
            seed.wrapping_add(P1).wrapping_add(P2),
            seed.wrapping_add(P2),
            seed,
            seed.wrapping_sub(P1),
        ];
        while at + 32 <= len {
            for (lane, acc) in lanes.iter_mut().enumerate() {
                *acc = round(*acc, u64_at(bytes, at + lane * 8));
            }
            at += 32;
        }
        let mut hash = lanes[0]
            .rotate_left(1)
            .wrapping_add(lanes[1].rotate_left(7))
            .wrapping_add(lanes[2].rotate_left(12))
            .wrapping_add(lanes[3].rotate_left(18));
        for lane in lanes {
            hash = merge(hash, lane);
        }
        hash
    } else {
        seed.wrapping_add(P5)
    };
    hash = hash.wrapping_add(len as u64);
    while at + 8 <= len {
        hash ^= round(0, u64_at(bytes, at));
        hash = hash.rotate_left(27).wrapping_mul(P1).wrapping_add(P4);
        at += 8;
    }
    if at + 4 <= len {
        let word = u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4-byte lane"));
        hash ^= u64::from(word).wrapping_mul(P1);
        hash = hash.rotate_left(23).wrapping_mul(P2).wrapping_add(P3);
        at += 4;
    }
    for &byte in &bytes[at..] {
        hash ^= u64::from(byte).wrapping_mul(P5);
        hash = hash.rotate_left(11).wrapping_mul(P1);
    }
    hash ^= hash >> 33;
    hash = hash.wrapping_mul(P2);
    hash ^= hash >> 29;
    hash = hash.wrapping_mul(P3);
    hash ^ (hash >> 32)
}

#[cfg(unix)]
fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> std::io::Result<()> {
    while !buf.is_empty() {
        let n = file.read_at(buf, offset)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "short read from PDF source",
            ));
        }
        offset += n as u64;
        let (_, rest) = buf.split_at_mut(n);
        buf = rest;
    }
    Ok(())
}

#[cfg(windows)]
fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> std::io::Result<()> {
    while !buf.is_empty() {
        let n = file.seek_read(buf, offset)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "short read from PDF source",
            ));
        }
        offset += n as u64;
        let (_, rest) = buf.split_at_mut(n);
        buf = rest;
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    use std::io::{Seek, SeekFrom};

    let mut file = file.try_clone()?;
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(buf)
}

impl Read for PdfRangeReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.remaining == 0 || buf.is_empty() {
            return Ok(0);
        }
        let len = self.remaining.min(buf.len());
        let end = self
            .offset
            .checked_add(len)
            .filter(|end| *end <= self.source.len())
            .ok_or_else(|| std::io::Error::other("stream range exceeds input length"))?;
        match self.source {
            PdfSource::Memory(data) => buf[..len].copy_from_slice(&data[self.offset..end]),
            PdfSource::File(source) => {
                read_exact_at(&source.file, &mut buf[..len], self.offset as u64)?
            }
        }
        self.offset = end;
        self.remaining -= len;
        Ok(len)
    }
}

thread_local! {
    /// Objects currently being fetched by `PdfReader::get_object` on this
    /// thread, keyed by reader address so independent readers never collide.
    static RESOLVING_OBJECTS: std::cell::RefCell<Vec<(usize, u32, u16)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// RAII marker for an in-progress object fetch (see `get_object`).
struct ResolvingGuard {
    key: (usize, u32, u16),
}

impl ResolvingGuard {
    fn enter(reader: &PdfReader, id: (u32, u16)) -> Option<Self> {
        let key = (reader as *const PdfReader as usize, id.0, id.1);
        RESOLVING_OBJECTS.with(|resolving| {
            let mut resolving = resolving.borrow_mut();
            if resolving.contains(&key) {
                return None;
            }
            resolving.push(key);
            Some(Self { key })
        })
    }
}

impl Drop for ResolvingGuard {
    fn drop(&mut self) {
        RESOLVING_OBJECTS.with(|resolving| {
            let mut resolving = resolving.borrow_mut();
            if let Some(index) = resolving.iter().rposition(|key| *key == self.key) {
                resolving.remove(index);
            }
        });
    }
}

struct LargeStreamLayout {
    number: u32,
    generation: u16,
    dict: PdfDictionary,
    stream_start: usize,
    length: usize,
}

pub struct PdfReader {
    source: PdfSource,
    version: String,
    xref: crate::fast_hash::ObjectMap<XrefEntry>,
    trailer: PdfDictionary,
    /// Cache of decoded object streams (`/Type /ObjStm`). Wrapped in an
    /// `RwLock` rather than a `RefCell` so the whole `PdfReader` — and therefore
    /// `ContentEngine` — is `Send + Sync`. This lets a single parsed engine be
    /// shared across rayon threads via `Arc` for parallel page extraction and
    /// rendering instead of cloning/reparsing the PDF per
    /// thread. Reads dominate; the lock is only taken for writing the first time
    /// a given object stream is decoded.
    object_stream_cache: RwLock<BoundedObjectStreamCache>,
    /// Parsed/decrypted ordinary objects for this immutable source revision.
    /// Large streams are skipped and both entry count and heap estimate are
    /// bounded, preventing cache growth from tracking hostile document size.
    object_cache: RwLock<BoundedObjectCache>,
    object_cache_hits: AtomicU64,
    object_cache_misses: AtomicU64,
    /// Prepared functions are scoped to this reader's immutable object/revision
    /// namespace. No document-byte hashing or process-global object IDs.
    pub(crate) function_cache: Arc<Mutex<crate::render::function::FunctionCache>>,
    encryption: Option<EncryptionContext>,
    startxref: usize,
    repair_diagnostics: Vec<ParserDiagnostic>,
    diagnostics: OnceLock<Vec<ParserDiagnostic>>,
    /// Sorted, deduplicated physical offsets of uncompressed objects plus
    /// `startxref`. Built once on first boundary lookup so successor queries
    /// are a binary search instead of a scan over every xref entry.
    object_boundaries: OnceLock<Box<[usize]>>,
}

impl PdfReader {
    pub fn from_path(path: impl AsRef<Path>) -> Result<Self> {
        Self::from_path_with_password(path, b"")
    }

    /// Open a PDF from a file path, supplying a user password for encrypted
    /// documents. For non-encrypted PDFs the password is ignored.
    pub fn from_path_with_password(path: impl AsRef<Path>, password: &[u8]) -> Result<Self> {
        let path = path.as_ref();
        let metadata_len = fs::metadata(path)?.len();
        let source = PdfSource::from_path(path)?;
        match Self::from_seekable_source_with_password(source, password) {
            Ok(reader) => Ok(reader),
            Err(primary) if metadata_len <= STREAMING_FULL_READ_FALLBACK_LIMIT => {
                match Self::from_bytes_with_password(fs::read(path)?, password) {
                    Ok(mut reader) => {
                        reader.repair_diagnostics.push(
                            ParserDiagnostic::new(
                                ParserSeverity::RecoverableError,
                                ParserCategory::Source,
                                "streaming_open_fell_back_to_full_read",
                                "file-backed range open failed; reopened through bounded full-read fallback",
                            )
                            .with_recovery("materialized file because it was below the configured fallback limit")
                            .incomplete(),
                        );
                        Ok(reader)
                    }
                    Err(_) => Err(primary),
                }
            }
            Err(primary) => Err(primary),
        }
    }

    pub fn from_bytes(data: Vec<u8>) -> Result<Self> {
        Self::from_bytes_with_password(data, b"")
    }

    /// Open a PDF from bytes in strict parser mode.
    ///
    /// Strict mode requires a discoverable `startxref`, a readable xref chain,
    /// and a trailer dictionary. It intentionally does not run the object-scan
    /// repair fallback that [`Self::from_bytes`] uses for damaged files.
    pub fn from_bytes_strict(data: Vec<u8>) -> Result<Self> {
        Self::from_bytes_strict_with_password(data, b"")
    }

    /// Strict parser-mode variant of [`Self::from_bytes_with_password`].
    pub fn from_bytes_strict_with_password(data: Vec<u8>, password: &[u8]) -> Result<Self> {
        let repair_diagnostics = Vec::new();
        let version = parse_header_version(&data)?;
        let mut xref = crate::fast_hash::ObjectMap::default();
        let mut trailer = None;
        let mut visited = HashSet::new();
        let startxref = find_startxref(&data)?;
        read_xref_chain(&data, startxref, &mut xref, &mut trailer, &mut visited)?;

        let trailer = trailer.ok_or_else(|| {
            WellfriendError::MalformedPdf("PDF did not contain a trailer dictionary".to_string())
        })?;

        let source = PdfSource::Memory(data);
        let encryption = setup_encryption(&source, &xref, &trailer, password)?;

        Ok(Self {
            source,
            version,
            xref,
            trailer,
            object_stream_cache: RwLock::new(BoundedObjectStreamCache::new(
                DEFAULT_OBJECT_STREAM_CACHE_LIMIT,
            )),
            object_cache: RwLock::new(BoundedObjectCache::new(
                DEFAULT_OBJECT_CACHE_ENTRIES,
                DEFAULT_OBJECT_CACHE_BYTES,
            )),
            object_cache_hits: AtomicU64::new(0),
            object_cache_misses: AtomicU64::new(0),
            function_cache: Arc::new(Mutex::new(crate::render::function::FunctionCache::default())),
            encryption,
            startxref,
            repair_diagnostics,
            diagnostics: OnceLock::new(),
            object_boundaries: OnceLock::new(),
        })
    }

    /// Open a PDF from bytes, supplying a user password for encrypted
    /// documents. For non-encrypted PDFs the password is ignored.
    ///
    /// For encrypted PDFs the password is verified against the `/U` entry; the
    /// supplied password is tried first, then the empty password as a fallback
    /// (the most common case in the wild — permission-only encryption). If no
    /// password verifies, [`WellfriendError::EncryptedPdf`] is returned.
    pub fn from_bytes_with_password(data: Vec<u8>, password: &[u8]) -> Result<Self> {
        let mut repair_diagnostics = Vec::new();
        let version = parse_header_version_lenient(&data, &mut repair_diagnostics);
        let data = compensate_header_junk_prefix(data, &mut repair_diagnostics);
        let mut xref = crate::fast_hash::ObjectMap::default();
        let mut trailer = None;
        let mut visited = HashSet::new();

        let startxref = match find_startxref(&data) {
            Ok(startxref) => {
                match read_xref_chain(&data, startxref, &mut xref, &mut trailer, &mut visited) {
                    Ok(()) => startxref,
                    Err(primary) => {
                        xref.clear();
                        trailer = None;
                        let recovered = recover_xref_chain(&data, &mut xref, &mut trailer)
                            .or_else(|_| {
                                rebuild_xref_from_object_scan(&data, &mut xref, &mut trailer)
                                    .map(|_| startxref)
                            })
                            .map_err(|_| primary)?;
                        repair_diagnostics.push(
                            ParserDiagnostic::new(
                                ParserSeverity::RecoverableError,
                                ParserCategory::Repair,
                                "xref_chain_rebuilt_from_object_scan",
                                "xref chain could not be trusted and was rebuilt from a bounded indirect-object scan",
                            )
                            .at_offset(startxref)
                            .with_recovery("discarded damaged xref chain and used recovered object offsets")
                            .incomplete(),
                        );
                        recovered
                    }
                }
            }
            Err(primary) => {
                let recovered = recover_xref_chain(&data, &mut xref, &mut trailer)
                    .or_else(|_| {
                        rebuild_xref_from_object_scan(&data, &mut xref, &mut trailer).map(|_| 0)
                    })
                    .map_err(|_| primary)?;
                repair_diagnostics.push(
                    ParserDiagnostic::new(
                        ParserSeverity::RecoverableError,
                        ParserCategory::Repair,
                        "missing_startxref_repaired",
                        "missing startxref was repaired by bounded indirect-object scan",
                    )
                    .with_recovery("built xref table from indirect-object headers")
                    .incomplete(),
                );
                recovered
            }
        };
        let repaired_offsets = repair_uncompressed_xref_offsets(&data, &mut xref);
        if repaired_offsets > 0 {
            repair_diagnostics.push(
                ParserDiagnostic::new(
                    ParserSeverity::RecoverableError,
                    ParserCategory::Repair,
                    "xref_offsets_repaired",
                    format!(
                        "{repaired_offsets} xref offset(s) were corrected by nearby object headers"
                    ),
                )
                .with_recovery(
                    "replaced damaged uncompressed xref offsets with scanned object offsets",
                )
                .incomplete(),
            );
        }

        let trailer = trailer.ok_or_else(|| {
            WellfriendError::MalformedPdf("PDF did not contain a trailer dictionary".to_string())
        })?;

        let source = PdfSource::Memory(data);
        let encryption = setup_encryption(&source, &xref, &trailer, password)?;

        Ok(Self {
            source,
            version,
            xref,
            trailer,
            object_stream_cache: RwLock::new(BoundedObjectStreamCache::new(
                DEFAULT_OBJECT_STREAM_CACHE_LIMIT,
            )),
            object_cache: RwLock::new(BoundedObjectCache::new(
                DEFAULT_OBJECT_CACHE_ENTRIES,
                DEFAULT_OBJECT_CACHE_BYTES,
            )),
            object_cache_hits: AtomicU64::new(0),
            object_cache_misses: AtomicU64::new(0),
            function_cache: Arc::new(Mutex::new(crate::render::function::FunctionCache::default())),
            encryption,
            startxref,
            repair_diagnostics,
            diagnostics: OnceLock::new(),
            object_boundaries: OnceLock::new(),
        })
    }

    /// Open a PDF from bytes using an explicit public-key security-handler
    /// provider. This path is used only for `/Filter /Adobe.PubSec` documents;
    /// it does not scan the filesystem or validate certificate trust.
    pub fn from_bytes_with_pubsec_provider(
        data: Vec<u8>,
        provider: &PubSecKeyProvider,
    ) -> Result<Self> {
        let mut repair_diagnostics = Vec::new();
        let version = parse_header_version_lenient(&data, &mut repair_diagnostics);
        let data = compensate_header_junk_prefix(data, &mut repair_diagnostics);
        let mut xref = crate::fast_hash::ObjectMap::default();
        let mut trailer = None;
        let mut visited = HashSet::new();

        let startxref = match find_startxref(&data) {
            Ok(startxref) => {
                match read_xref_chain(&data, startxref, &mut xref, &mut trailer, &mut visited) {
                    Ok(()) => startxref,
                    Err(primary) => {
                        xref.clear();
                        trailer = None;
                        let recovered = recover_xref_chain(&data, &mut xref, &mut trailer)
                            .or_else(|_| {
                                rebuild_xref_from_object_scan(&data, &mut xref, &mut trailer)
                                    .map(|_| startxref)
                            })
                            .map_err(|_| primary)?;
                        repair_diagnostics.push(
                            ParserDiagnostic::new(
                                ParserSeverity::RecoverableError,
                                ParserCategory::Repair,
                                "xref_chain_rebuilt_from_object_scan",
                                "xref chain could not be trusted and was rebuilt from a bounded indirect-object scan",
                            )
                            .at_offset(startxref)
                            .with_recovery("discarded damaged xref chain and used recovered object offsets")
                            .incomplete(),
                        );
                        recovered
                    }
                }
            }
            Err(primary) => {
                let recovered = recover_xref_chain(&data, &mut xref, &mut trailer)
                    .or_else(|_| {
                        rebuild_xref_from_object_scan(&data, &mut xref, &mut trailer).map(|_| 0)
                    })
                    .map_err(|_| primary)?;
                repair_diagnostics.push(
                    ParserDiagnostic::new(
                        ParserSeverity::RecoverableError,
                        ParserCategory::Repair,
                        "missing_startxref_repaired",
                        "missing startxref was repaired by bounded indirect-object scan",
                    )
                    .with_recovery("built xref table from indirect-object headers")
                    .incomplete(),
                );
                recovered
            }
        };
        let repaired_offsets = repair_uncompressed_xref_offsets(&data, &mut xref);
        if repaired_offsets > 0 {
            repair_diagnostics.push(
                ParserDiagnostic::new(
                    ParserSeverity::RecoverableError,
                    ParserCategory::Repair,
                    "xref_offsets_repaired",
                    format!(
                        "{repaired_offsets} xref offset(s) were corrected by nearby object headers"
                    ),
                )
                .with_recovery(
                    "replaced damaged uncompressed xref offsets with scanned object offsets",
                )
                .incomplete(),
            );
        }

        let trailer = trailer.ok_or_else(|| {
            WellfriendError::MalformedPdf("PDF did not contain a trailer dictionary".to_string())
        })?;

        let source = PdfSource::Memory(data);
        let encryption = setup_encryption_pubsec(&source, &xref, &trailer, provider)?;

        Ok(Self {
            source,
            version,
            xref,
            trailer,
            object_stream_cache: RwLock::new(BoundedObjectStreamCache::new(
                DEFAULT_OBJECT_STREAM_CACHE_LIMIT,
            )),
            object_cache: RwLock::new(BoundedObjectCache::new(
                DEFAULT_OBJECT_CACHE_ENTRIES,
                DEFAULT_OBJECT_CACHE_BYTES,
            )),
            object_cache_hits: AtomicU64::new(0),
            object_cache_misses: AtomicU64::new(0),
            function_cache: Arc::new(Mutex::new(crate::render::function::FunctionCache::default())),
            encryption,
            startxref,
            repair_diagnostics,
            diagnostics: OnceLock::new(),
            object_boundaries: OnceLock::new(),
        })
    }

    fn from_seekable_source_with_password(source: PdfSource, password: &[u8]) -> Result<Self> {
        let mut repair_diagnostics = Vec::new();
        let prefix = source.read_prefix(1024)?;
        let version = parse_header_version_lenient(&prefix, &mut repair_diagnostics);
        let mut xref = crate::fast_hash::ObjectMap::default();
        let mut trailer = None;
        let mut visited = HashSet::new();
        let startxref = find_startxref_from_source(&source)?;

        read_xref_chain_from_source(&source, startxref, &mut xref, &mut trailer, &mut visited)?;

        let trailer = trailer.ok_or_else(|| {
            WellfriendError::MalformedPdf("PDF did not contain a trailer dictionary".to_string())
        })?;
        let encryption = setup_encryption(&source, &xref, &trailer, password)?;

        Ok(Self {
            source,
            version,
            xref,
            trailer,
            object_stream_cache: RwLock::new(BoundedObjectStreamCache::new(
                DEFAULT_OBJECT_STREAM_CACHE_LIMIT,
            )),
            object_cache: RwLock::new(BoundedObjectCache::new(
                DEFAULT_OBJECT_CACHE_ENTRIES,
                DEFAULT_OBJECT_CACHE_BYTES,
            )),
            object_cache_hits: AtomicU64::new(0),
            object_cache_misses: AtomicU64::new(0),
            function_cache: Arc::new(Mutex::new(crate::render::function::FunctionCache::default())),
            encryption,
            startxref,
            repair_diagnostics,
            diagnostics: OnceLock::new(),
            object_boundaries: OnceLock::new(),
        })
    }

    /// The active encryption context, if this document is encrypted and was
    /// successfully unlocked.
    pub fn encryption(&self) -> Option<&EncryptionContext> {
        self.encryption.as_ref()
    }

    /// True when the document is encrypted and a decryption context is active.
    pub fn is_encrypted(&self) -> bool {
        self.encryption.is_some()
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    /// Total size of the input PDF in bytes (the length of the parsed buffer).
    /// Reported by the `info` tool.
    pub fn file_size(&self) -> usize {
        self.source.len()
    }

    /// Standalone evaluator cache only. Caller-owned renderer caches expose
    /// their own counters and are not included in this snapshot.
    pub fn function_cache_metrics(&self) -> crate::render::function::FunctionCacheMetrics {
        self.function_cache
            .lock()
            .map(|cache| cache.metrics())
            .unwrap_or_default()
    }

    /// Snapshot of revision-local ordinary-object reuse. Counters are relaxed
    /// telemetry only and never participate in parsing decisions.
    pub fn object_cache_metrics(&self) -> PdfObjectCacheMetrics {
        let cache = self
            .object_cache
            .read()
            .expect("object cache lock poisoned");
        PdfObjectCacheMetrics {
            hits: self.object_cache_hits.load(Ordering::Relaxed),
            misses: self.object_cache_misses.load(Ordering::Relaxed),
            entries: cache.objects.len(),
            estimated_bytes: cache.total_bytes,
        }
    }

    /// Configure this reader's standalone function cache without changing any
    /// caller-owned render cache. Zero disables retention, not evaluation.
    pub fn set_function_cache_byte_limit(&self, bytes: usize) -> Result<()> {
        let mut cache = self.function_cache.lock().map_err(|_| {
            WellfriendError::ParseError("standalone function cache lock poisoned".into())
        })?;
        cache.set_byte_limit(bytes);
        Ok(())
    }

    /// Structured diagnostics collected during parser open/repair.
    pub fn parser_diagnostics(&self) -> &[ParserDiagnostic] {
        self.diagnostics
            .get_or_init(|| {
                let mut diagnostics = self
                    .source
                    .as_bytes()
                    .map(crate::parser_report::diagnose_pdf_bytes)
                    .unwrap_or_default();
                diagnostics.extend(self.repair_diagnostics.iter().cloned());
                diagnostics
            })
            .as_slice()
    }

    /// Source/laziness metrics that can be reported without forcing object parsing.
    pub fn source_metrics(&self) -> ParserSourceMetrics {
        ParserSourceMetrics {
            file_size_bytes: self.source.len(),
            file_backed: matches!(self.source, PdfSource::File(_)),
            startxref: Some(self.startxref),
            xref_entries: self.xref.len(),
            objects_known: self.object_ids().len(),
            objects_parsed_during_open: 0,
            object_streams_decoded_during_open: 0,
            bytes_read_during_open: match self.source {
                PdfSource::Memory(_) => Some(self.source.len()),
                PdfSource::File(_) => None,
            },
        }
    }

    /// The exact original file bytes, as opened. Digital-signature verification
    /// hashes the bytes selected by a signature's `/ByteRange` against these —
    /// it must use the raw bytes, never a re-serialization.
    pub fn file_bytes(&self) -> &[u8] {
        self.source.file_bytes()
    }

    /// 64-bit identity of the opened bytes for binding in-process caches to
    /// this revision. In-memory input hashes every byte. A path-backed file
    /// whose bytes were never materialized hashes its path, length,
    /// modification time, head, tail and evenly spaced samples instead, so
    /// rendering one page of a large file does not read all of it.
    pub(crate) fn content_revision(&self) -> u64 {
        const SAMPLE: usize = 4096;
        const EDGE: usize = 64 * 1024;
        const SAMPLES: usize = 64;
        let source = match &self.source {
            PdfSource::Memory(data) => return xxh64(data, 0),
            PdfSource::File(source) => source,
        };
        if let Some(bytes) = source.raw_cache.get() {
            return xxh64(bytes, 0);
        }
        let len = source.len;
        let mut material = Vec::with_capacity(2 * EDGE + SAMPLES * SAMPLE + 256);
        material.extend_from_slice(source.path.to_string_lossy().as_bytes());
        material.extend_from_slice(&(len as u64).to_le_bytes());
        let modified = source
            .file
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |elapsed| elapsed.as_nanos());
        material.extend_from_slice(&modified.to_le_bytes());
        let mut take = |offset: usize, count: usize| {
            let count = count.min(len.saturating_sub(offset));
            if count > 0 {
                if let Ok(bytes) = source.read_at(offset, count) {
                    material.extend_from_slice(&bytes);
                }
            }
        };
        if len <= 2 * EDGE + SAMPLES * SAMPLE {
            take(0, len);
        } else {
            take(0, EDGE);
            let span = len - 2 * EDGE;
            for index in 0..SAMPLES {
                take(EDGE + span / SAMPLES * index, SAMPLE);
            }
            take(len - EDGE, EDGE);
        }
        xxh64(&material, 0)
    }

    /// Byte offset recorded by the latest `startxref` marker.
    pub fn startxref_offset(&self) -> usize {
        self.startxref
    }

    /// SHA-256 (lowercase hex) of the opened file's bytes, read in chunks so a
    /// path-backed file is not materialized. Equals
    /// `resource_digest(self.file_bytes())`, including its empty-input
    /// digest when the file cannot be read.
    pub(crate) fn file_sha256_hex(&self) -> String {
        if let Some(bytes) = self.source.as_bytes() {
            return crate::versioning::resource_digest(bytes);
        }
        let mut hasher = <sha2::Sha256 as sha2::Digest>::new();
        let len = self.source.len();
        let mut offset = 0usize;
        while offset < len {
            let chunk = (len - offset).min(4 << 20);
            match self.source.read_at(offset, chunk) {
                Ok(bytes) => <sha2::Sha256 as sha2::Digest>::update(&mut hasher, &bytes),
                Err(_) => return crate::versioning::resource_digest(self.file_bytes()),
            }
            offset += chunk;
        }
        <sha2::Sha256 as sha2::Digest>::finalize(hasher)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    /// The first `len` bytes of the opened file (fewer for a shorter file),
    /// read without materializing the rest of a path-backed file. Empty when
    /// the file cannot be read, as `file_bytes()` is then.
    pub(crate) fn file_prefix(&self, len: usize) -> Vec<u8> {
        let len = len.min(self.source.len());
        self.source.read_at(0, len).unwrap_or_default()
    }

    /// Length of the opened file, without reading it.
    pub fn source_len(&self) -> usize {
        self.source.len()
    }

    /// Whether the opened file's last byte is an end-of-line marker.
    pub(crate) fn source_ends_with_eol(&self) -> Result<bool> {
        let len = self.source.len();
        if len == 0 {
            return Ok(false);
        }
        let last = self.source.read_at(len - 1, 1)?;
        Ok(matches!(last.first(), Some(b'\n' | b'\r')))
    }

    /// The raw, resolved `/Encrypt` dictionary, if the document is encrypted.
    ///
    /// The `/Encrypt` dictionary's own verifier strings (`/O`, `/U`, `/OE`,
    /// `/UE`, `/Perms`) are **not** encrypted (PDF 32000-1 §7.6.1). They must
    /// therefore be read WITHOUT the per-object decryption pass that
    /// [`Self::get_object`] applies — otherwise the reader would AES/RC4-decrypt
    /// the plaintext verifiers and corrupt them (e.g. a 16-byte `/Perms`
    /// decrypts to empty). We parse the `/Encrypt` object straight from the file
    /// bytes, exactly as encryption setup does. Returns `None` for unencrypted
    /// documents and on any parse failure.
    pub fn encrypt_dictionary(&self) -> Option<PdfDictionary> {
        let encrypt = self.trailer.get("Encrypt")?;
        resolve_encrypt_dict(&self.source, &self.xref, encrypt)
            .ok()
            .flatten()
    }

    pub fn trailer(&self) -> &PdfDictionary {
        &self.trailer
    }

    pub fn size(&self) -> Option<i64> {
        self.trailer.get_integer("Size")
    }

    pub fn root_reference(&self) -> Option<(u32, u16)> {
        self.trailer.get_reference("Root")
    }

    /// The first element of the trailer `/ID` array, if present. The PDF
    /// writer copies this into manipulated output so the produced file keeps a
    /// stable identifier derived from a source document.
    pub fn first_file_id(&self) -> Option<Vec<u8>> {
        match self.trailer.get("ID") {
            Some(PdfObject::Array(arr)) => match arr.first() {
                Some(PdfObject::String(bytes)) => Some(bytes.clone()),
                _ => None,
            },
            _ => None,
        }
    }

    /// The trailer `/Info` reference, if present. The document information
    /// dictionary holds metadata (Title, Author, Producer, …); the PDF writer
    /// copies it into rewritten/manipulated output when available.
    pub fn info_reference(&self) -> Option<(u32, u16)> {
        self.trailer.get_reference("Info")
    }

    /// Enumerate every in-use indirect object id `(number, generation)` known
    /// to the cross-reference table, in ascending object-number order.
    ///
    /// Free entries (object 0 and any other `f` entries) are excluded, as are
    /// compressed *container* streams' sub-objects' duplicates — each logical
    /// object appears once. Objects stored inside an object stream
    /// (`XrefEntry::Compressed`) are reported with the generation `0` the xref
    /// stream assigns them, so they can be fetched via [`Self::get_object`].
    ///
    /// This is the enumeration the [`crate::writer`] uses for a faithful
    /// whole-document round-trip (copy every object, identity-renumber, emit a
    /// fresh file). For page-level manipulation (merge/split/extract) the
    /// writer instead walks a dependency closure and never needs this.
    /// True when the source stores objects inside compressed object streams
    /// (PDF 1.5+). Content-preserving rewrites keep that packing so the output
    /// is not inflated by writing every small object out in full.
    pub fn uses_object_streams(&self) -> bool {
        self.xref
            .values()
            .any(|entry| matches!(entry, XrefEntry::Compressed { .. }))
    }

    pub fn object_ids(&self) -> Vec<(u32, u16)> {
        let mut ids: Vec<(u32, u16)> = self
            .xref
            .iter()
            .filter(|(_, entry)| !matches!(entry, XrefEntry::Free))
            .map(|((number, generation), _)| (*number, *generation))
            .collect();
        ids.sort_unstable();
        ids
    }

    /// Definitions written by an append-only plaintext transaction. This is a
    /// physical write set, not a claim that every rewritten value differs.
    /// Compressed objects also change when their containing ObjStm changes.
    pub(crate) fn incremental_definition_ids_since(
        &self,
        previous: &Self,
    ) -> Result<Vec<(u32, u16)>> {
        if self.is_encrypted()
            || previous.is_encrypted()
            || !self.file_bytes().starts_with(previous.file_bytes())
        {
            return Err(WellfriendError::invalid_input(
                "incremental definition comparison requires an unchanged plaintext prefix",
            ));
        }
        for (id, entry) in &previous.xref {
            crate::cancel::check_current_cancel("incremental source identity comparison")?;
            if !matches!(entry, XrefEntry::Free)
                && self
                    .xref
                    .get(id)
                    .is_none_or(|entry| matches!(entry, XrefEntry::Free))
            {
                return Err(WellfriendError::invalid_input(
                    "incremental source definition was removed",
                ));
            }
        }
        let mut changed = Vec::new();
        for (id, entry) in &self.xref {
            crate::cancel::check_current_cancel("incremental output definition comparison")?;
            if matches!(entry, XrefEntry::Free) {
                continue;
            }
            let container_changed = match entry {
                XrefEntry::Compressed { stream_obj, .. } => {
                    self.xref.get(&(*stream_obj, 0)) != previous.xref.get(&(*stream_obj, 0))
                }
                _ => false,
            };
            if previous.xref.get(id) != Some(entry) || container_changed {
                changed.push(*id);
            }
        }
        changed.sort_unstable();
        Ok(changed)
    }

    pub fn get_object(&self, number: u32, generation: u16) -> Result<PdfObject> {
        // An object the caches keep is copied out; one they do not keep is
        // moved out without a copy.
        self.get_object_shared(number, generation)
            .map(Arc::unwrap_or_clone)
    }

    /// [`Self::get_object`] without the copy: cached objects (including
    /// stream bytes) are shared by reference count.
    pub fn get_object_shared(&self, number: u32, generation: u16) -> Result<Arc<PdfObject>> {
        let id = (number, generation);
        if let Some(object) = self
            .object_cache
            .read()
            .expect("object cache lock poisoned")
            .get(&id)
        {
            self.object_cache_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(Arc::clone(object));
        }
        self.object_cache_misses.fetch_add(1, Ordering::Relaxed);
        let entry = self
            .xref
            .get(&id)
            .cloned()
            .ok_or(WellfriendError::MissingObject { number, generation })?;
        // A stream whose /Length refers to the stream itself (directly or via
        // its object stream) would re-enter this fetch forever. Refuse the
        // nested fetch; the parser then delimits the body by `endstream`.
        let _resolving = ResolvingGuard::enter(self, id).ok_or_else(|| {
            WellfriendError::ParseError(format!(
                "object {number} {generation} is already being resolved (self-reference)"
            ))
        })?;

        match entry {
            XrefEntry::Free => Err(WellfriendError::MissingObject { number, generation }),
            XrefEntry::Uncompressed { offset } => {
                let parsed = self.parse_uncompressed_object_at(offset)?;
                if parsed.number != number || parsed.generation != generation {
                    return Err(WellfriendError::MissingObject { number, generation });
                }
                let object = Arc::new(self.decrypt_object(parsed.object, number, generation)?);
                self.object_cache
                    .write()
                    .expect("object cache lock poisoned")
                    .insert(id, Arc::clone(&object));
                Ok(object)
            }
            XrefEntry::Compressed { stream_obj, index } => {
                // Objects stored inside an object stream are decrypted as part
                // of decrypting the containing ObjStm, so they must NOT be
                // decrypted again here (PDF 32000-1 §7.6.2 note).
                self.ensure_object_stream_cached(stream_obj)?;
                let cached = {
                    let cache = self
                        .object_stream_cache
                        .read()
                        .expect("object stream cache lock poisoned");
                    let objects = cache
                        .get(&stream_obj)
                        .ok_or(WellfriendError::MissingObject { number, generation })?;
                    match objects.get(&number) {
                        Some((actual_index, object)) if *actual_index == index => {
                            Some(Arc::clone(object))
                        }
                        _ => None,
                    }
                };
                if let Some(object) = cached {
                    return Ok(object);
                }
                // An object stream may hold several copies of one object
                // number; the cache keeps the first, and the xref entry's
                // member index selects the copy that is meant.
                let (member_number, object) = self.object_stream_member(stream_obj, index)?;
                if member_number != number {
                    return Err(WellfriendError::MissingObject { number, generation });
                }
                Ok(Arc::new(object))
            }
        }
    }

    /// Return the original byte range containing an uncompressed indirect
    /// object. This is intentionally unavailable for object-stream members:
    /// callers that need a raw-byte binding (for example PDF signature
    /// `/Contents` versus `/ByteRange`) must not guess a synthetic source
    /// range for compressed objects.
    pub fn uncompressed_object_range(
        &self,
        number: u32,
        generation: u16,
    ) -> Option<std::ops::Range<usize>> {
        let XrefEntry::Uncompressed { offset } = self.xref.get(&(number, generation))? else {
            return None;
        };
        let end = self
            .next_object_boundary(*offset)
            .unwrap_or_else(|| self.source.len());
        (*offset < end && end <= self.source.len()).then_some(*offset..end)
    }

    pub(crate) fn content_stream_range(
        &self,
        number: u32,
        generation: u16,
    ) -> Result<Option<ContentStreamRange<'_>>> {
        if self.encryption.is_some() {
            return Ok(None);
        }

        let Some(XrefEntry::Uncompressed { offset }) =
            self.xref.get(&(number, generation)).cloned()
        else {
            return Ok(None);
        };
        let header_bytes = self
            .source
            .read_from(offset, STREAMING_STREAM_HEADER_READ_LIMIT)?;
        let mut parser = PdfParser::with_resolver(&header_bytes, 0, Some(self))?;
        let header = match parser.parse_indirect_stream_header() {
            Ok(header) => header,
            Err(_) => return Ok(None),
        };
        if header.number != number || header.generation != generation {
            return Ok(None);
        }
        let stream_start = offset.checked_add(header.stream_start).ok_or_else(|| {
            WellfriendError::MalformedPdf("stream start offset overflows".to_string())
        })?;
        let window_end = self
            .next_object_boundary(offset)
            .unwrap_or_else(|| self.source.len())
            .min(self.source.len());
        // Trust the declared /Length only when `endstream` follows it inside
        // the object; otherwise (Length too short, too long, or missing) find
        // the real end of the body, as Poppler does.
        let declared_length = header
            .length
            .and_then(|length| usize::try_from(length).ok());
        let declared_end = declared_length
            .and_then(|length| stream_start.checked_add(length))
            .filter(|end| *end <= window_end);
        let mut stream_start = stream_start;
        let mut verified_end = match declared_end {
            Some(end) if self.endstream_follows(end, window_end)? => Some(end),
            _ => None,
        };
        // Junk after the `stream` keyword on its line (`stream   "x"`): the
        // data starts on the next line when /Length confirms it (PDFium).
        let keyword_line_ends = header.stream_start > 0
            && matches!(header_bytes[header.stream_start - 1], b'\n' | b'\r');
        if verified_end.is_none() && !keyword_line_ends {
            let next_line = header_bytes[header.stream_start..]
                .iter()
                .position(|byte| matches!(byte, b'\r' | b'\n'))
                .map(|rel| {
                    let eol = header.stream_start + rel;
                    let skip = if header_bytes[eol] == b'\r'
                        && header_bytes.get(eol + 1) == Some(&b'\n')
                    {
                        2
                    } else {
                        1
                    };
                    offset + eol + skip
                });
            if let (Some(start), Some(length)) = (next_line, declared_length) {
                if let Some(end) = start.checked_add(length).filter(|end| *end <= window_end) {
                    if self.endstream_follows(end, window_end)? {
                        stream_start = start;
                        verified_end = Some(end);
                    }
                }
            }
        }
        let stream_end = match verified_end {
            Some(end) => end,
            None => {
                let Some(end) = self.scan_stream_end(stream_start, window_end)? else {
                    return Ok(None);
                };
                log::warn!(
                    "content stream {number} {generation}: /Length {:?} does not end at endstream; using scanned length {}",
                    header.length,
                    end - stream_start
                );
                end
            }
        };
        let length = stream_end - stream_start;
        Ok(Some(ContentStreamRange {
            dict: header.dict,
            reader: PdfRangeReader {
                source: &self.source,
                offset: stream_start,
                remaining: length,
            },
        }))
    }

    /// True when `endstream` (after optional whitespace) starts at `offset`.
    fn endstream_follows(&self, offset: usize, window_end: usize) -> Result<bool> {
        const PROBE_BYTES: usize = 64;
        if offset >= window_end {
            return Ok(false);
        }
        let probe = self
            .source
            .read_at(offset, (window_end - offset).min(PROBE_BYTES))?;
        let start = probe
            .iter()
            .position(|byte| !is_pdf_whitespace(*byte))
            .unwrap_or(probe.len());
        Ok(crate::parser::endstream_keyword_at(&probe, start))
    }

    /// Offset where a stream body really ends: the first `endstream` after
    /// `stream_start` inside the object window, minus one preceding EOL.
    fn scan_stream_end(&self, stream_start: usize, window_end: usize) -> Result<Option<usize>> {
        if stream_start > window_end {
            return Ok(None);
        }
        let owned;
        let window: &[u8] = match self.source.as_bytes() {
            Some(data) => &data[stream_start..window_end],
            None => {
                owned = self
                    .source
                    .read_at(stream_start, window_end - stream_start)?;
                &owned
            }
        };
        // Like PDFium, end at the first `endstream` or `endobj` that stands
        // as a keyword, so `eendstream`, `endstream.` or `(endstream ...)`
        // inside the data do not cut it short; with neither keyword, a bare
        // `endstream` still ends it.
        let keyword_end = crate::parser::find_keyword(window, 0, b"endstream");
        let keyword_endobj = crate::parser::find_keyword(window, 0, b"endobj");
        let marker = match (keyword_end, keyword_endobj) {
            (Some(end), Some(endobj)) => end.min(endobj),
            (Some(end), None) => end,
            (None, Some(endobj)) => endobj,
            (None, None) => match find_marker_accelerated(window, b"endstream") {
                Some(end) => end,
                None => return Ok(None),
            },
        };
        let mut end = marker;
        if end > 0 && window[end - 1] == b'\n' {
            end -= 1;
            if end > 0 && window[end - 1] == b'\r' {
                end -= 1;
            }
        } else if end > 0 && window[end - 1] == b'\r' {
            end -= 1;
        }
        Ok(Some(stream_start + end))
    }

    fn parse_uncompressed_object_at(&self, offset: usize) -> Result<crate::parser::IndirectObject> {
        if let Some(data) = self.source.as_bytes() {
            let mut parser = PdfParser::with_resolver(data, offset, Some(self))?;
            return parser.parse_indirect_object();
        }

        if let Some(parsed) = self.parse_large_file_stream_at(offset)? {
            return Ok(parsed);
        }
        let bytes = self.read_object_window(offset)?;
        let mut parser = PdfParser::with_resolver(&bytes, 0, Some(self))?;
        parser.parse_indirect_object()
    }

    /// Locate a large stream object without reading its body: parse only the
    /// header, then verify the `endstream ... endobj` trailer at the declared
    /// length inside the object's window. Any deviation (non-stream, missing or
    /// invalid Length, trailer mismatch, small object) returns `None` so the
    /// general window parser handles the object with its usual recovery.
    fn large_stream_layout(
        &self,
        offset: usize,
        min_object_bytes: usize,
    ) -> Result<Option<LargeStreamLayout>> {
        const TRAILER_PROBE_BYTES: usize = 4096;
        const INITIAL_HEADER_PROBE_BYTES: usize = 16 * 1024;
        if offset > self.source.len() {
            return Ok(None);
        }
        let end = self
            .next_object_boundary(offset)
            .unwrap_or_else(|| self.source.len())
            .min(self.source.len());
        if end <= offset || end - offset < min_object_bytes {
            return Ok(None);
        }
        // Most stream dictionaries are small: probe a short prefix first and
        // only widen to the streaming header limit when the dictionary does
        // not fit, so the body is not read twice.
        let window = end - offset;
        let mut header = None;
        for limit in [
            INITIAL_HEADER_PROBE_BYTES,
            STREAMING_STREAM_HEADER_READ_LIMIT,
        ] {
            let header_len = window.min(limit);
            let header_bytes = self.source.read_at(offset, header_len)?;
            let mut parser = PdfParser::with_resolver(&header_bytes, 0, Some(self))?;
            if let Ok(parsed) = parser.parse_indirect_stream_header() {
                // The EOL after `stream` must have been fully observed;
                // otherwise the body start could be misplaced at the probe end.
                if header_len == window || parsed.stream_start.saturating_add(2) <= header_len {
                    header = Some(parsed);
                    break;
                }
            }
            if header_len == window {
                break;
            }
        }
        let Some(header) = header else {
            return Ok(None);
        };
        let Some(length) = header
            .length
            .and_then(|length| usize::try_from(length).ok())
        else {
            return Ok(None);
        };
        let Some(stream_start) = offset.checked_add(header.stream_start) else {
            return Ok(None);
        };
        let Some(stream_end) = stream_start.checked_add(length) else {
            return Ok(None);
        };
        if stream_end > end {
            return Ok(None);
        }
        let probe_len = (end - stream_end).min(TRAILER_PROBE_BYTES);
        let tail = self.source.read_at(stream_end, probe_len)?;
        let Some(trailer_end) = crate::parser::stream_object_trailer_end(&tail) else {
            return Ok(None);
        };
        // `endobj` must be followed by a delimiter that the probe actually
        // observed, unless the probe reached the object window's end.
        if trailer_end == tail.len() && stream_end + probe_len < end {
            return Ok(None);
        }
        Ok(Some(LargeStreamLayout {
            number: header.number,
            generation: header.generation,
            dict: header.dict,
            stream_start,
            length,
        }))
    }

    /// File-backed fast path for large stream objects: read the body straight
    /// into its final buffer instead of reading the whole object window and
    /// then copying the body out of it.
    fn parse_large_file_stream_at(
        &self,
        offset: usize,
    ) -> Result<Option<crate::parser::IndirectObject>> {
        const MIN_FAST_PATH_OBJECT_BYTES: usize = 256 * 1024;
        let Some(layout) = self.large_stream_layout(offset, MIN_FAST_PATH_OBJECT_BYTES)? else {
            return Ok(None);
        };
        let raw = self.source.read_at(layout.stream_start, layout.length)?;
        Ok(Some(crate::parser::IndirectObject {
            number: layout.number,
            generation: layout.generation,
            object: PdfObject::Stream {
                dict: layout.dict,
                raw,
            },
        }))
    }

    /// Dictionary of a large, unencrypted, uncompressed stream object without
    /// reading its body. Writers that copy such streams verbatim use this to
    /// discover references now and fetch the body only when serializing it.
    /// Returns `None` whenever the general object path must be used instead.
    pub(crate) fn large_stream_dictionary(
        &self,
        number: u32,
        generation: u16,
    ) -> Result<Option<PdfDictionary>> {
        if self.encryption.is_some() {
            return Ok(None);
        }
        let Some(XrefEntry::Uncompressed { offset }) = self.xref.get(&(number, generation)) else {
            return Ok(None);
        };
        // Deferring a body costs one short header read now; anything this
        // large is worth not retaining until serialization.
        const MIN_DEFERRED_OBJECT_BYTES: usize = 16 * 1024;
        let Some(layout) = self.large_stream_layout(*offset, MIN_DEFERRED_OBJECT_BYTES)? else {
            return Ok(None);
        };
        if layout.number != number || layout.generation != generation {
            return Ok(None);
        }
        Ok(Some(layout.dict))
    }

    fn read_object_window(&self, offset: usize) -> Result<Vec<u8>> {
        if offset > self.source.len() {
            return Err(WellfriendError::ParseError(format!(
                "object offset {offset} is beyond input length {}",
                self.source.len()
            )));
        }
        let end = self
            .next_object_boundary(offset)
            .unwrap_or_else(|| self.source.len());
        if end <= offset {
            return Err(WellfriendError::ParseError(format!(
                "object offset {offset} has no readable range"
            )));
        }
        self.source.read_at(offset, end - offset)
    }

    fn next_object_boundary(&self, offset: usize) -> Option<usize> {
        let boundaries = self.object_boundaries.get_or_init(|| {
            let mut offsets: Vec<usize> = self
                .xref
                .values()
                .filter_map(|entry| match entry {
                    XrefEntry::Uncompressed { offset } => Some(*offset),
                    _ => None,
                })
                .chain(std::iter::once(self.startxref))
                .collect();
            offsets.sort_unstable();
            offsets.dedup();
            offsets.into_boxed_slice()
        });
        let index = boundaries.partition_point(|candidate| *candidate <= offset);
        boundaries.get(index).copied()
    }

    /// Recursively decrypt the strings and stream bytes inside a freshly-parsed
    /// top-level (uncompressed) object.
    ///
    /// No-op when the document is not encrypted, so the non-encrypted code path
    /// is unchanged. Structural cross-reference streams (`/Type /XRef`) are
    /// never encrypted and are left untouched; object streams (`/Type /ObjStm`)
    /// ARE encrypted and are decrypted here (their sub-objects are then parsed
    /// from the already-decrypted bytes and not decrypted again).
    fn decrypt_object(&self, obj: PdfObject, obj_num: u32, gen_num: u16) -> Result<PdfObject> {
        let ctx = match &self.encryption {
            None => return Ok(obj),
            Some(ctx) => ctx,
        };
        self.decrypt_object_inner(obj, obj_num, gen_num, ctx)
    }

    fn decrypt_object_inner(
        &self,
        obj: PdfObject,
        obj_num: u32,
        gen_num: u16,
        ctx: &EncryptionContext,
    ) -> Result<PdfObject> {
        Ok(match obj {
            PdfObject::String(bytes) => PdfObject::String(decrypt_bytes_by_method(
                &bytes,
                ctx,
                obj_num,
                gen_num,
                &ctx.string_method,
            )?),
            PdfObject::Stream { dict, raw } => {
                match dict.get_name("Type") {
                    // Cross-reference streams are never encrypted.
                    Some("XRef") => PdfObject::Stream { dict, raw },
                    // Metadata streams stay plaintext when /EncryptMetadata is false.
                    Some("Metadata") if !ctx.encrypt_metadata => PdfObject::Stream { dict, raw },
                    _ => {
                        let method = stream_crypt_method(&dict, ctx);
                        let decrypted =
                            decrypt_bytes_by_method(&raw, ctx, obj_num, gen_num, &method)?;
                        // String values inside the stream dictionary are also
                        // encrypted; decrypt them too.
                        let dict = match self.decrypt_object_inner(
                            PdfObject::Dictionary(dict),
                            obj_num,
                            gen_num,
                            ctx,
                        )? {
                            PdfObject::Dictionary(d) => d,
                            // decrypt_object_inner on a Dictionary always yields
                            // a Dictionary; this arm is unreachable in practice.
                            _ => PdfDictionary::empty(),
                        };
                        PdfObject::Stream {
                            dict,
                            raw: decrypted,
                        }
                    }
                }
            }
            PdfObject::Array(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(self.decrypt_object_inner(item, obj_num, gen_num, ctx)?);
                }
                PdfObject::Array(out)
            }
            PdfObject::Dictionary(dict) => {
                let mut out = PdfDictionary::empty();
                for (key, value) in dict.iter() {
                    out.insert(
                        key.clone(),
                        self.decrypt_object_inner(value.clone(), obj_num, gen_num, ctx)?,
                    );
                }
                PdfObject::Dictionary(out)
            }
            // Integers, reals, booleans, names, references, null: unchanged.
            other => other,
        })
    }

    pub fn resolve(&self, object: PdfObject) -> Result<PdfObject> {
        if !matches!(object, PdfObject::Reference { .. }) {
            return Ok(object);
        }
        // Chains are at most 64 deep: a small vector beats a hashed set.
        let mut visited = Vec::new();
        self.resolve_inner(object, &mut visited, 0)
    }

    pub fn get_and_resolve(&self, number: u32, generation: u16) -> Result<PdfObject> {
        let object = self.get_object(number, generation)?;
        self.resolve(object)
    }

    fn resolve_inner(
        &self,
        object: PdfObject,
        visited: &mut Vec<(u32, u16)>,
        depth: usize,
    ) -> Result<PdfObject> {
        if depth > 64 {
            return Err(WellfriendError::MalformedPdf(
                "reference resolution exceeded depth limit".to_string(),
            ));
        }
        match object {
            PdfObject::Reference { number, generation } => {
                if visited.contains(&(number, generation)) {
                    return Err(WellfriendError::MalformedPdf(format!(
                        "reference cycle at {number} {generation}"
                    )));
                }
                visited.push((number, generation));
                let resolved = self.get_object(number, generation)?;
                self.resolve_inner(resolved, visited, depth + 1)
            }
            other => Ok(other),
        }
    }

    fn ensure_object_stream_cached(&self, stream_obj: u32) -> Result<()> {
        // Fast path: already cached. Release the read lock before doing any
        // parsing work.
        if self
            .object_stream_cache
            .read()
            .expect("object stream cache lock poisoned")
            .contains_key(&stream_obj)
        {
            return Ok(());
        }
        // Parse WITHOUT holding the lock: `parse_object_stream` calls back into
        // `get_object`, which may itself acquire this lock for a *different*
        // object stream. Holding the write lock across that recursion would
        // deadlock. Parsing the same stream twice under a race is harmless and
        // idempotent (the result is value-identical), so we accept that and let
        // the last writer win.
        let objects = self
            .parse_object_stream(stream_obj)?
            .into_iter()
            .map(|(number, (index, object))| (number, (index, Arc::new(object))))
            .collect();
        self.object_stream_cache
            .write()
            .expect("object stream cache lock poisoned")
            .insert(stream_obj, objects);
        Ok(())
    }

    fn parse_object_stream(&self, stream_obj: u32) -> Result<HashMap<u32, (u32, PdfObject)>> {
        let stream = self.get_object(stream_obj, 0)?;
        let (dict, raw) = stream.as_stream().ok_or_else(|| {
            WellfriendError::MalformedPdf(format!("object {stream_obj} 0 is not an object stream"))
        })?;
        if dict.get_name("Type") != Some("ObjStm") {
            return Err(WellfriendError::MalformedPdf(format!(
                "object {stream_obj} 0 is not /Type /ObjStm"
            )));
        }
        let limits = metadata_decode_limits();
        let decoded = crate::filters::decode_stream_with_limits(&stream, self, &limits)?;
        let n = required_positive_usize(dict, "N")?;
        if n > MAX_OBJECT_STREAM_OBJECTS {
            return Err(WellfriendError::ResourceLimit(format!(
                "object stream declares {n} objects, exceeding limit {MAX_OBJECT_STREAM_OBJECTS}"
            )));
        }
        let first = required_nonnegative_usize(dict, "First")?;
        let _ = raw;
        parse_object_stream_data(&decoded, n, first, Some(self))
    }

    /// Parse the object at member `index` of object stream `stream_obj`,
    /// returning its object number and value.
    fn object_stream_member(&self, stream_obj: u32, index: u32) -> Result<(u32, PdfObject)> {
        let stream = self.get_object(stream_obj, 0)?;
        let (dict, _) = stream.as_stream().ok_or_else(|| {
            WellfriendError::MalformedPdf(format!("object {stream_obj} 0 is not an object stream"))
        })?;
        let limits = metadata_decode_limits();
        let decoded = crate::filters::decode_stream_with_limits(&stream, self, &limits)?;
        let n = required_positive_usize(dict, "N")?;
        let first = required_nonnegative_usize(dict, "First")?;
        let index = index as usize;
        if index >= n || first > decoded.len() {
            return Err(WellfriendError::MalformedPdf(format!(
                "object stream {stream_obj} has no member {index}"
            )));
        }
        let header = &decoded[..first];
        let mut pos = 0usize;
        let mut member = (0u64, 0u64);
        for _ in 0..=index {
            member = (
                read_u64_token(header, &mut pos)?,
                read_u64_token(header, &mut pos)?,
            );
        }
        let number = u32::try_from(member.0).map_err(|_| {
            WellfriendError::MalformedPdf(
                "object stream object number does not fit in u32".to_string(),
            )
        })?;
        let offset = usize::try_from(member.1)
            .ok()
            .and_then(|offset| first.checked_add(offset))
            .filter(|offset| *offset < decoded.len())
            .ok_or_else(|| {
                WellfriendError::MalformedPdf(format!(
                    "object stream offset for object {number} exceeds decoded length"
                ))
            })?;
        let mut parser = PdfParser::with_resolver(&decoded, offset, Some(self))?;
        Ok((number, parser.parse_object()?))
    }
}

fn setup_encryption(
    source: &PdfSource,
    xref: &crate::fast_hash::ObjectMap<XrefEntry>,
    trailer: &PdfDictionary,
    password: &[u8],
) -> Result<Option<EncryptionContext>> {
    let Some(encrypt_obj) = trailer.get("Encrypt") else {
        return Ok(None); // not encrypted
    };

    let encrypt_dict = match resolve_encrypt_dict(source, xref, encrypt_obj)? {
        Some(dict) => dict,
        None => return Err(WellfriendError::EncryptedDocument),
    };

    let info = match EncryptionInfo::from_dict(&encrypt_dict) {
        Ok(info) => info,
        Err(_) => return Err(WellfriendError::EncryptedDocument),
    };

    // V5 (AES-256, R5/R6) — entirely different key derivation path.
    if info.is_v5() {
        return setup_encryption_v5(password, &info);
    }

    let file_id = extract_file_id(trailer);

    let make_ctx = |file_key: SecretBytes, authenticated_as_owner: bool| EncryptionContext {
        file_key,
        is_aes: info.is_aes(),
        is_v5: false,
        stream_method: info.stream_method.clone(),
        string_method: info.string_method.clone(),
        embedded_file_method: info.embedded_file_method.clone(),
        crypt_filters: info.crypt_filters.clone(),
        encrypt_metadata: info.encrypt_metadata,
        authenticated_as_owner,
        permissions: info.p,
    };

    // Authenticate the explicitly supplied credential as owner and then user
    // before trying the empty-user fallback. Otherwise a document with an
    // empty user password can silently downgrade a valid non-empty owner
    // password to restricted user authority. If one credential verifies as
    // both, retaining owner authority is the non-lossy interpretation.
    if !password.is_empty() {
        let recovered = crate::crypto::recover_user_password_from_owner(password, &info);
        if verify_user_password(&recovered, &info, &file_id) {
            let file_key = compute_encryption_key(&recovered, &info, &file_id);
            return Ok(Some(make_ctx(file_key, true)));
        }
        if verify_user_password(password, &info, &file_id) {
            let file_key = compute_encryption_key(password, &info, &file_id);
            return Ok(Some(make_ctx(file_key, false)));
        }
    }

    // Empty-user-password fallback is intentionally user authority. Treating
    // it as owner authority would escalate an ambiguous empty credential.
    if verify_user_password(b"", &info, &file_id) {
        let file_key = compute_encryption_key(b"", &info, &file_id);
        return Ok(Some(make_ctx(file_key, false)));
    }

    if info.stream_method == CryptMethod::None && info.string_method == CryptMethod::None {
        return Ok(None);
    }

    Err(WellfriendError::EncryptedPdf(
        "PDF is password-protected; provide the correct password".to_string(),
    ))
}

fn setup_encryption_pubsec(
    source: &PdfSource,
    xref: &crate::fast_hash::ObjectMap<XrefEntry>,
    trailer: &PdfDictionary,
    provider: &PubSecKeyProvider,
) -> Result<Option<EncryptionContext>> {
    let Some(encrypt_obj) = trailer.get("Encrypt") else {
        return Ok(None);
    };
    let encrypt_dict = match resolve_encrypt_dict(source, xref, encrypt_obj)? {
        Some(dict) => dict,
        None => return Err(WellfriendError::EncryptedDocument),
    };
    let filter = encrypt_dict.get_name("Filter").unwrap_or("");
    if filter != "Adobe.PubSec" {
        return Err(WellfriendError::UnsupportedFeature(format!(
            "public-key provider open requires /Filter /Adobe.PubSec, got /{filter}"
        )));
    }
    let info = parse_pubsec_encryption_info(&encrypt_dict)?;
    let recovered = recover_pubsec_file_key(&info, provider)?;
    let is_v5 = matches!(info.stream_method, CryptMethod::AesV3)
        || matches!(info.string_method, CryptMethod::AesV3)
        || matches!(info.embedded_file_method, CryptMethod::AesV3);
    Ok(Some(EncryptionContext {
        file_key: recovered.file_key,
        is_aes: matches!(info.stream_method, CryptMethod::AesV2),
        is_v5,
        stream_method: info.stream_method,
        string_method: info.string_method,
        embedded_file_method: info.embedded_file_method,
        crypt_filters: info.crypt_filters,
        encrypt_metadata: info.encrypt_metadata,
        authenticated_as_owner: false,
        permissions: recovered.permissions.unwrap_or(u32::MAX) as i32,
    }))
}

/// Set up decryption for a V5 (AES-256, R5/R6) document.
///
/// Tries the supplied password as a user password, then as an owner password,
/// then both again with the empty password as a fallback.
fn setup_encryption_v5(
    password: &[u8],
    info: &EncryptionInfo,
) -> Result<Option<EncryptionContext>> {
    // Build candidate list: supplied owner then user, followed by the
    // deliberately non-escalating empty-user fallback.
    struct Candidate<'a> {
        pwd: &'a [u8],
        is_owner: bool,
    }

    let mut candidates: Vec<Candidate> = Vec::new();
    if !password.is_empty() {
        candidates.push(Candidate {
            pwd: password,
            is_owner: true,
        });
        candidates.push(Candidate {
            pwd: password,
            is_owner: false,
        });
    }
    // Always try an empty user password as fallback (permission-only
    // encryption). Do not interpret an empty credential as owner authority.
    candidates.push(Candidate {
        pwd: b"",
        is_owner: false,
    });

    for c in &candidates {
        let verified = if c.is_owner {
            verify_v5_owner_password(c.pwd, info)
        } else {
            verify_v5_user_password(c.pwd, info)
        };

        if !verified {
            continue;
        }

        let file_key_result = if c.is_owner {
            derive_v5_file_key_from_owner(c.pwd, info)
        } else {
            derive_v5_file_key_from_user(c.pwd, info)
        };

        let file_key = match file_key_result {
            Ok(k) => k,
            Err(_) => continue,
        };

        // /Perms verification: confirms the file key is correct and
        // permissions haven't been tampered with. Log a warning on failure
        // but don't reject — some writers produce slightly non-conformant
        // /Perms blocks while the key itself is correct.
        if !verify_v5_perms(&file_key, info) {
            log::warn!("V5 /Perms magic-byte check failed; proceeding with derived key");
        }

        return Ok(Some(EncryptionContext {
            file_key,
            is_aes: false, // V5 uses AES-256 directly, not the is_aes (AES-128) flag
            is_v5: true,
            stream_method: info.stream_method.clone(),
            string_method: info.string_method.clone(),
            embedded_file_method: info.embedded_file_method.clone(),
            crypt_filters: info.crypt_filters.clone(),
            encrypt_metadata: info.encrypt_metadata,
            authenticated_as_owner: c.is_owner,
            permissions: info.p,
        }));
    }

    if info.stream_method == CryptMethod::None && info.string_method == CryptMethod::None {
        return Ok(None);
    }

    Err(WellfriendError::EncryptedPdf(
        "PDF is password-protected; provide the correct password".to_string(),
    ))
}

/// Extract the first element of the trailer `/ID` array (used in key
/// derivation). Returns an empty vector when `/ID` is absent.
fn extract_file_id(trailer: &PdfDictionary) -> Vec<u8> {
    match trailer.get("ID") {
        Some(PdfObject::Array(arr)) => match arr.first() {
            Some(PdfObject::String(bytes)) => bytes.clone(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

fn resolve_encrypt_dict(
    source: &PdfSource,
    xref: &crate::fast_hash::ObjectMap<XrefEntry>,
    object: &PdfObject,
) -> Result<Option<PdfDictionary>> {
    match object {
        PdfObject::Dictionary(dict) => Ok(Some(dict.clone())),
        PdfObject::Reference { number, generation } => {
            let Some(XrefEntry::Uncompressed { offset }) = xref.get(&(*number, *generation)) else {
                return Ok(None);
            };
            let bytes;
            let (data, parser_offset): (&[u8], usize) = if let Some(data) = source.as_bytes() {
                (data, *offset)
            } else {
                bytes = read_object_window_from_source(source, xref, *offset, None)?;
                (&bytes, 0)
            };
            let mut parser = PdfParser::new(data, parser_offset)?;
            let parsed = parser.parse_indirect_object()?;
            match parsed.object {
                PdfObject::Dictionary(dict) => Ok(Some(dict)),
                _ => Ok(None),
            }
        }
        _ => Ok(None),
    }
}

fn read_object_window_from_source(
    source: &PdfSource,
    xref: &crate::fast_hash::ObjectMap<XrefEntry>,
    offset: usize,
    startxref: Option<usize>,
) -> Result<Vec<u8>> {
    if offset > source.len() {
        return Err(WellfriendError::ParseError(format!(
            "object offset {offset} is beyond input length {}",
            source.len()
        )));
    }
    let end = xref
        .values()
        .filter_map(|entry| match entry {
            XrefEntry::Uncompressed { offset: candidate } if *candidate > offset => {
                Some(*candidate)
            }
            _ => None,
        })
        .chain(startxref.filter(|candidate| *candidate > offset))
        .min()
        .unwrap_or_else(|| source.len());
    if end <= offset {
        return Err(WellfriendError::ParseError(format!(
            "object offset {offset} has no readable range"
        )));
    }
    source.read_at(offset, end - offset)
}

impl ParserResolver for PdfReader {
    fn resolve_for_parser(&self, object: &PdfObject) -> Result<PdfObject> {
        self.resolve(object.clone())
    }
}

fn stream_crypt_method(dict: &PdfDictionary, ctx: &EncryptionContext) -> CryptMethod {
    if let Some(name) = explicit_crypt_filter_name(dict) {
        return if name == "Identity" {
            CryptMethod::None
        } else {
            ctx.crypt_filters.get(name).cloned().unwrap_or_else(|| {
                if dict.get_name("Type") == Some("EmbeddedFile") {
                    ctx.embedded_file_method.clone()
                } else {
                    ctx.stream_method.clone()
                }
            })
        };
    }
    if dict.get_name("Type") == Some("EmbeddedFile") {
        ctx.embedded_file_method.clone()
    } else {
        ctx.stream_method.clone()
    }
}

fn explicit_crypt_filter_name(dict: &PdfDictionary) -> Option<&str> {
    let filter_obj = dict.get("Filter").or_else(|| dict.get("F"))?;
    let has_crypt = match filter_obj {
        PdfObject::Name(name) => name == "Crypt",
        PdfObject::Array(items) => items
            .iter()
            .any(|item| matches!(item, PdfObject::Name(name) if name == "Crypt")),
        _ => false,
    };
    if !has_crypt {
        return None;
    }

    let params_obj = dict.get("DecodeParms").or_else(|| dict.get("DP"));
    match params_obj {
        Some(PdfObject::Dictionary(params)) => params.get_name("Name"),
        Some(PdfObject::Array(items)) => {
            let idx = crypt_filter_index(filter_obj)?;
            items
                .get(idx)
                .and_then(PdfObject::as_dict)?
                .get_name("Name")
        }
        _ => None,
    }
}

fn crypt_filter_index(filter_obj: &PdfObject) -> Option<usize> {
    match filter_obj {
        PdfObject::Name(name) if name == "Crypt" => Some(0),
        PdfObject::Array(items) => items
            .iter()
            .position(|item| matches!(item, PdfObject::Name(name) if name == "Crypt")),
        _ => None,
    }
}

fn method_is_aes128(method: &CryptMethod) -> bool {
    matches!(method, CryptMethod::AesV2)
}

fn method_is_aes256(method: &CryptMethod) -> bool {
    matches!(method, CryptMethod::AesV3)
}

fn decrypt_bytes_by_method(
    data: &[u8],
    ctx: &EncryptionContext,
    obj_num: u32,
    gen_num: u16,
    method: &CryptMethod,
) -> Result<Vec<u8>> {
    match method {
        CryptMethod::None => Ok(data.to_vec()),
        CryptMethod::V2 | CryptMethod::AesV2 | CryptMethod::AesV3 => Ok(decrypt_string(
            data,
            &ctx.file_key,
            obj_num,
            gen_num,
            method_is_aes128(method),
            method_is_aes256(method),
        )),
        CryptMethod::AesV4 => aes256_gcm_decrypt_pdf_object(data, &ctx.file_key),
    }
}

fn read_xref_chain(
    data: &[u8],
    startxref: usize,
    xref: &mut crate::fast_hash::ObjectMap<XrefEntry>,
    trailer: &mut Option<PdfDictionary>,
    visited: &mut HashSet<usize>,
) -> Result<()> {
    let mut next = Some(startxref);
    let mut depth = 0usize;
    while let Some(offset) = next {
        if depth >= MAX_XREF_CHAIN_DEPTH {
            return Err(WellfriendError::ResourceLimit(format!(
                "xref /Prev chain exceeded depth limit of {MAX_XREF_CHAIN_DEPTH}"
            )));
        }
        depth += 1;
        if !visited.insert(offset) {
            return Err(WellfriendError::MalformedPdf(format!(
                "cyclic xref chain at offset {offset}"
            )));
        }
        let section = read_xref_section(data, offset, xref)?;
        if trailer.is_none() {
            *trailer = Some(section.trailer.clone());
        }

        if let Some(xref_stm) = section.xref_stm {
            if xref_stm != offset && !visited.contains(&xref_stm) {
                let _ = read_xref_section(data, xref_stm, xref)?;
            }
        }

        next = section.prev;
    }
    Ok(())
}

fn read_xref_chain_from_source(
    source: &PdfSource,
    startxref: usize,
    xref: &mut crate::fast_hash::ObjectMap<XrefEntry>,
    trailer: &mut Option<PdfDictionary>,
    visited: &mut HashSet<usize>,
) -> Result<()> {
    let mut next = Some(startxref);
    let mut depth = 0usize;
    while let Some(offset) = next {
        if depth >= MAX_XREF_CHAIN_DEPTH {
            return Err(WellfriendError::ResourceLimit(format!(
                "xref /Prev chain exceeded depth limit of {MAX_XREF_CHAIN_DEPTH}"
            )));
        }
        depth += 1;
        if !visited.insert(offset) {
            return Err(WellfriendError::MalformedPdf(format!(
                "cyclic xref chain at offset {offset}"
            )));
        }
        let section = read_xref_section_from_source(source, offset, xref)?;
        if trailer.is_none() {
            *trailer = Some(section.trailer.clone());
        }

        if let Some(xref_stm) = section.xref_stm {
            if xref_stm != offset && !visited.contains(&xref_stm) {
                let _ = read_xref_section_from_source(source, xref_stm, xref)?;
            }
        }

        next = section.prev;
    }
    Ok(())
}

fn repair_uncompressed_xref_offsets(
    data: &[u8],
    xref: &mut crate::fast_hash::ObjectMap<XrefEntry>,
) -> usize {
    let needs_repair = xref.iter().any(|(&(number, generation), entry)| {
        matches!(
            entry,
            XrefEntry::Uncompressed { offset }
                if !indirect_object_header_at_matches(data, *offset, number, generation)
        )
    });
    if !needs_repair {
        return 0;
    }

    let scanned = scan_indirect_object_headers(data);
    let mut repaired_count = 0usize;
    for (&(number, generation), entry) in xref.iter_mut() {
        let XrefEntry::Uncompressed { offset } = entry else {
            continue;
        };
        if indirect_object_header_at_matches(data, *offset, number, generation) {
            continue;
        }
        if let Some(repaired) = scanned.get(&(number, generation)) {
            *offset = *repaired;
            repaired_count += 1;
        }
    }
    repaired_count
}

/// Recover the newest complete xref chain when `startxref` itself is damaged.
///
/// Hybrid-reference PDFs end in a classic xref table whose `/XRefStm` points
/// at a supplementary xref stream.  Looking only for `/Type /XRef` objects can
/// therefore select that incomplete supplement and omit ordinary objects such
/// as the catalog.  Collect both classic tables and xref-stream objects, try
/// them newest-first, and let the normal chain reader combine `/Prev` and
/// `/XRefStm` sections with its usual newest-revision precedence.
fn recover_xref_chain(
    data: &[u8],
    xref: &mut crate::fast_hash::ObjectMap<XrefEntry>,
    trailer: &mut Option<PdfDictionary>,
) -> Result<usize> {
    let stream_spans = stream_data_spans(data);
    let mut candidates = Vec::new();

    let mut cursor = 0usize;
    while cursor < data.len() {
        let Some(relative) = find_marker_accelerated(&data[cursor..], b"xref") else {
            break;
        };
        let offset = cursor + relative;
        let boundary_before = offset == 0 || !data[offset - 1].is_ascii_alphanumeric();
        let boundary_after = data
            .get(offset + 4)
            .copied()
            .is_none_or(|byte| !byte.is_ascii_alphanumeric());
        if boundary_before && boundary_after && !offset_in_spans(offset, &stream_spans) {
            candidates.push(offset);
        }
        cursor = offset + 4;
    }

    for offset in scan_indirect_object_headers(data).into_values() {
        let Ok(mut parser) = PdfParser::new(data, offset) else {
            continue;
        };
        let Ok(parsed) = parser.parse_indirect_object() else {
            continue;
        };
        if matches!(
            parsed.object,
            PdfObject::Stream { ref dict, .. } if dict.get_name("Type") == Some("XRef")
        ) {
            candidates.push(offset);
        }
    }
    candidates.sort_unstable_by(|left, right| right.cmp(left));
    candidates.dedup();

    for offset in candidates {
        let mut recovered_xref = crate::fast_hash::ObjectMap::default();
        let mut recovered_trailer = None;
        let mut visited = HashSet::new();
        if read_xref_chain(
            data,
            offset,
            &mut recovered_xref,
            &mut recovered_trailer,
            &mut visited,
        )
        .is_ok()
            && recovered_trailer.as_ref().is_some_and(|candidate| {
                candidate
                    .get_reference("Root")
                    .is_some_and(|root| recovered_xref.contains_key(&root))
            })
        {
            *xref = recovered_xref;
            *trailer = recovered_trailer;
            return Ok(offset);
        }
    }

    Err(WellfriendError::MalformedPdf(
        "could not locate a recoverable xref chain".to_string(),
    ))
}

fn rebuild_xref_from_object_scan(
    data: &[u8],
    xref: &mut crate::fast_hash::ObjectMap<XrefEntry>,
    trailer: &mut Option<PdfDictionary>,
) -> Result<()> {
    let scanned = scan_indirect_object_headers(data);
    if scanned.is_empty() {
        return Err(WellfriendError::MalformedPdf(
            "fallback object scan found no indirect objects".to_string(),
        ));
    }
    if scanned.len() > MAX_FALLBACK_XREF_OBJECTS {
        return Err(WellfriendError::ResourceLimit(format!(
            "fallback object scan found more than {MAX_FALLBACK_XREF_OBJECTS} objects"
        )));
    }

    xref.clear();
    let mut max_object = 0u32;
    for (&(number, generation), &offset) in &scanned {
        if number == 0 {
            continue;
        }
        max_object = max_object.max(number);
        xref.insert((number, generation), XrefEntry::Uncompressed { offset });
    }

    let mut rebuilt = find_last_trailer_dictionary(data).unwrap_or_else(PdfDictionary::empty);
    if rebuilt.get("Root").is_none() {
        if let Some((number, generation)) = find_catalog_reference(data, &scanned) {
            rebuilt.insert("Root", PdfObject::Reference { number, generation });
        }
    }
    if rebuilt.get("Size").is_none() {
        rebuilt.insert("Size", PdfObject::Integer(i64::from(max_object) + 1));
    }
    if rebuilt.get("Root").is_none() {
        return Err(WellfriendError::MalformedPdf(
            "fallback object scan could not recover trailer /Root".to_string(),
        ));
    }
    *trailer = Some(rebuilt);
    Ok(())
}

fn find_last_trailer_dictionary(data: &[u8]) -> Option<PdfDictionary> {
    let marker = b"trailer";
    let mut positions = Vec::new();
    let mut start = 0usize;
    while start <= data.len() {
        let Some(rel) = find_marker_accelerated(&data[start..], marker) else {
            break;
        };
        let pos = start + rel;
        positions.push(pos);
        start = pos + 1;
    }
    for pos in positions.into_iter().rev() {
        let dict_pos = pos + marker.len();
        let Ok(mut parser) = PdfParser::new(data, dict_pos) else {
            continue;
        };
        let Ok(PdfObject::Dictionary(dict)) = parser.parse_object() else {
            continue;
        };
        return Some(dict);
    }
    None
}

fn find_catalog_reference(data: &[u8], scanned: &HashMap<(u32, u16), usize>) -> Option<(u32, u16)> {
    let mut candidates: Vec<((u32, u16), usize)> =
        scanned.iter().map(|(id, offset)| (*id, *offset)).collect();
    candidates
        .sort_unstable_by_key(|((number, generation), offset)| (*number, *generation, *offset));
    for ((number, generation), offset) in candidates {
        let Ok(mut parser) = PdfParser::new(data, offset) else {
            continue;
        };
        let Ok(parsed) = parser.parse_indirect_object() else {
            continue;
        };
        let Some(dict) = parsed.object.as_dict() else {
            continue;
        };
        if dict.get_name("Type") == Some("Catalog") && dict.get_reference("Pages").is_some() {
            return Some((number, generation));
        }
    }
    None
}

fn scan_indirect_object_headers(data: &[u8]) -> HashMap<(u32, u16), usize> {
    let mut offsets = HashMap::new();
    // Headers that do not start a line (`>>4 0 obj`, `]2 0 obj`) are still
    // objects to PDFium's rebuild; they fill in numbers no line-start header
    // claims.
    let mut mid_line = HashMap::new();
    let stream_spans = stream_data_spans(data);
    let marker = b" obj";
    let mut rel = 0usize;
    while rel <= data.len() {
        let Some(found) = find_marker_accelerated(&data[rel..], marker) else {
            break;
        };
        rel += found;
        let line_start = data[..rel]
            .iter()
            .rposition(|byte| *byte == b'\r' || *byte == b'\n')
            .map_or(0, |pos| pos + 1);
        let object_start = skip_ws_and_comments(data, line_start);
        match mid_line_object_header_start(data, line_start, rel) {
            // A second header later on a line (`5 0 obj [...] >6 0 obj`).
            Some(start) if start > object_start => {
                if !offset_in_spans(start, &stream_spans) {
                    if let Some(id) = parse_indirect_object_header(data, start) {
                        mid_line.insert(id, start);
                    }
                }
            }
            _ => {
                if !offset_in_spans(object_start, &stream_spans) {
                    if let Some(id) = parse_indirect_object_header(data, object_start) {
                        offsets.insert(id, object_start);
                    }
                }
            }
        }
        rel += 1;
    }
    for (id, offset) in mid_line {
        offsets.entry(id).or_insert(offset);
    }
    offsets
}

/// The start of an `N G` object header that ends right before the ` obj`
/// marker at `marker`, when it follows a delimiter or whitespace within the
/// line that starts at `line_start`.
fn mid_line_object_header_start(data: &[u8], line_start: usize, marker: usize) -> Option<usize> {
    let mut pos = marker;
    let digits_before = |mut pos: usize| -> Option<usize> {
        let end = pos;
        while pos > line_start && data[pos - 1].is_ascii_digit() {
            pos -= 1;
        }
        (pos < end).then_some(pos)
    };
    pos = digits_before(pos)?;
    let mut spaces = 0;
    while pos > line_start && matches!(data[pos - 1], b' ' | b'\t') {
        pos -= 1;
        spaces += 1;
    }
    if spaces == 0 {
        return None;
    }
    pos = digits_before(pos)?;
    if pos > line_start {
        let before = data[pos - 1];
        if !(is_pdf_whitespace(before) || is_delimiter(before)) {
            return None;
        }
    }
    Some(pos)
}

fn stream_data_spans(data: &[u8]) -> Vec<(usize, usize)> {
    let marker = b"stream";
    let mut spans = Vec::new();
    let mut pos = 0usize;
    while pos <= data.len() {
        let Some(rel) = find_marker_accelerated(&data[pos..], marker) else {
            break;
        };
        let stream_pos = pos + rel;
        let after_marker = stream_pos + marker.len();
        let Some(data_start) = stream_data_start(data, after_marker) else {
            pos = after_marker;
            continue;
        };
        // Without an `endstream` the data has no known end: like PDFium's
        // rebuild, keep scanning it for object headers.
        let Some(data_end) = find_endstream(data, data_start) else {
            pos = after_marker;
            continue;
        };
        spans.push((data_start, data_end));
        pos = data_end.saturating_add(b"endstream".len()).min(data.len());
    }
    spans
}

fn stream_data_start(data: &[u8], pos: usize) -> Option<usize> {
    match data.get(pos).copied() {
        Some(b'\r') if data.get(pos + 1).copied() == Some(b'\n') => Some(pos + 2),
        Some(b'\r' | b'\n') => Some(pos + 1),
        _ => None,
    }
}

fn find_endstream(data: &[u8], start: usize) -> Option<usize> {
    if start > data.len() {
        return None;
    }
    find_marker_accelerated(&data[start..], b"endstream").map(|rel| start + rel)
}

fn offset_in_spans(offset: usize, spans: &[(usize, usize)]) -> bool {
    spans
        .iter()
        .any(|(start, end)| (*start..*end).contains(&offset))
}

fn indirect_object_header_at_matches(
    data: &[u8],
    offset: usize,
    number: u32,
    generation: u16,
) -> bool {
    parse_indirect_object_header(data, offset) == Some((number, generation))
}

fn parse_indirect_object_header(data: &[u8], offset: usize) -> Option<(u32, u16)> {
    let mut pos = offset;
    let number = u32::try_from(read_u64_token(data, &mut pos).ok()?).ok()?;
    let generation = u16::try_from(read_u64_token(data, &mut pos).ok()?).ok()?;
    let token = read_token(data, &mut pos).ok()?;
    (token == b"obj").then_some((number, generation))
}

#[derive(Clone, Debug)]
struct XrefSection {
    trailer: PdfDictionary,
    prev: Option<usize>,
    xref_stm: Option<usize>,
}

fn read_xref_section(
    data: &[u8],
    offset: usize,
    xref: &mut crate::fast_hash::ObjectMap<XrefEntry>,
) -> Result<XrefSection> {
    let offset = skip_ws_and_comments(data, offset);
    if bytes_at(data, offset, b"xref") {
        read_classic_xref(data, offset, xref)
    } else if let Ok(section) = read_xref_stream(data, offset, xref) {
        Ok(section)
    } else if let Some(repaired) = nearby_classic_xref_offset(data, offset) {
        read_classic_xref(data, repaired, xref)
    } else {
        read_xref_stream(data, offset, xref)
    }
}

fn read_xref_section_from_source(
    source: &PdfSource,
    offset: usize,
    xref: &mut crate::fast_hash::ObjectMap<XrefEntry>,
) -> Result<XrefSection> {
    let base = offset.saturating_sub(64);
    let available = source.len().saturating_sub(base);
    let limit = available.min(STREAMING_XREF_READ_LIMIT);
    let mut read_len = limit.min(STREAMING_INITIAL_XREF_READ);

    loop {
        let data = source.read_at(base, read_len)?;
        let mut section_xref = crate::fast_hash::ObjectMap::default();
        match read_xref_section(&data, offset - base, &mut section_xref) {
            Ok(section) => {
                for ((object_number, generation), entry) in section_xref {
                    insert_xref_entry(xref, object_number, generation, entry)?;
                }
                return Ok(section);
            }
            Err(error) => {
                if read_len >= limit {
                    return Err(error);
                }
            }
        }
        read_len = read_len.saturating_mul(2).min(limit);
    }
}

fn nearby_classic_xref_offset(data: &[u8], offset: usize) -> Option<usize> {
    let start = offset.saturating_sub(64);
    let end = offset.saturating_add(1024).min(data.len());
    data.get(start..end).and_then(|slice| {
        let mut candidates = Vec::new();
        let mut rel_start = 0usize;
        while rel_start <= slice.len() {
            let Some(rel) = find_marker_accelerated(&slice[rel_start..], b"xref") else {
                break;
            };
            let rel = rel_start + rel;
            let pos = start + rel;
            let is_word = pos == 0
                || data
                    .get(pos - 1)
                    .copied()
                    .is_none_or(|b| !b.is_ascii_alphabetic());
            if is_word {
                candidates.push(pos);
            }
            rel_start = rel + 1;
        }
        candidates
            .into_iter()
            .min_by_key(|candidate| candidate.abs_diff(offset))
    })
}

fn read_classic_xref(
    data: &[u8],
    mut pos: usize,
    xref: &mut crate::fast_hash::ObjectMap<XrefEntry>,
) -> Result<XrefSection> {
    if !bytes_at(data, pos, b"xref") {
        return Err(WellfriendError::MalformedPdf(format!(
            "xref table expected at offset {pos}"
        )));
    }
    pos += b"xref".len();

    loop {
        pos = skip_ws_and_comments(data, pos);
        if bytes_at(data, pos, b"trailer") {
            pos += b"trailer".len();
            break;
        }

        let start = read_u64_token(data, &mut pos)?;
        let count = read_u64_token(data, &mut pos)?;
        if count > MAX_XREF_ENTRIES.saturating_sub(xref.len()) as u64 {
            return Err(WellfriendError::ResourceLimit(format!(
                "xref subsection declares {count} entries beyond the remaining limit"
            )));
        }
        // Each entry occupies at least 18 bytes, so the reservation never
        // exceeds what the remaining input could actually contain.
        xref.reserve((count as usize).min(data.len().saturating_sub(pos) / 18));
        for i in 0..count {
            let source_number = start.checked_add(i).ok_or_else(|| {
                WellfriendError::MalformedPdf("xref object number overflows".to_string())
            })?;
            let object_number = u32::try_from(source_number).map_err(|_| {
                WellfriendError::MalformedPdf("xref object number does not fit in u32".to_string())
            })?;
            let byte_offset = read_u64_token(data, &mut pos)?;
            let generation = read_u64_token(data, &mut pos)?;
            let status = read_token(data, &mut pos)?;
            let entry = match status {
                b"n" => XrefEntry::Uncompressed {
                    offset: usize::try_from(byte_offset).map_err(|_| {
                        WellfriendError::MalformedPdf(
                            "xref offset is too large for this platform".to_string(),
                        )
                    })?,
                },
                b"f" => XrefEntry::Free,
                other => {
                    return Err(WellfriendError::MalformedPdf(format!(
                        "invalid xref entry status {}",
                        String::from_utf8_lossy(other)
                    )));
                }
            };
            let generation = match status {
                b"f" => u16::try_from(generation).unwrap_or(u16::MAX),
                _ => u16::try_from(generation).map_err(|_| {
                    WellfriendError::MalformedPdf("xref generation does not fit in u16".to_string())
                })?,
            };
            insert_xref_entry(xref, object_number, generation, entry)?;
        }
    }

    let mut parser = PdfParser::new(data, pos)?;
    let trailer_obj = parser.parse_object()?;
    let trailer = match trailer_obj {
        PdfObject::Dictionary(dict) => dict,
        other => {
            return Err(WellfriendError::MalformedPdf(format!(
                "classic xref trailer must be a dictionary, got {}",
                other.variant_name()
            )));
        }
    };
    Ok(XrefSection {
        prev: optional_offset(&trailer, "Prev")?,
        xref_stm: optional_offset(&trailer, "XRefStm")?,
        trailer,
    })
}

fn read_xref_stream(
    data: &[u8],
    offset: usize,
    xref: &mut crate::fast_hash::ObjectMap<XrefEntry>,
) -> Result<XrefSection> {
    let mut parser = PdfParser::new(data, offset)?;
    let parsed = parser.parse_indirect_object()?;
    let PdfObject::Stream { dict, raw } = parsed.object else {
        return Err(WellfriendError::MalformedPdf(format!(
            "xref stream offset {offset} did not point to a stream"
        )));
    };
    if dict.get_name("Type") != Some("XRef") {
        return Err(WellfriendError::MalformedPdf(format!(
            "xref stream object {} {} is not /Type /XRef",
            parsed.number, parsed.generation
        )));
    }
    let limits = metadata_decode_limits();
    let decoded = crate::filters::decode_stream_from_dict_with_limits(&dict, &raw, &limits)?;
    for (object_number, generation, entry) in parse_xref_stream_entries(&dict, &decoded)? {
        insert_xref_entry(xref, object_number, generation, entry)?;
    }
    Ok(XrefSection {
        prev: optional_offset(&dict, "Prev")?,
        xref_stm: optional_offset(&dict, "XRefStm")?,
        trailer: dict,
    })
}

pub(crate) fn parse_xref_stream_entries(
    dict: &PdfDictionary,
    raw: &[u8],
) -> Result<Vec<(u32, u16, XrefEntry)>> {
    let widths = required_integer_array(dict, "W")?;
    if widths.len() != 3 {
        return Err(WellfriendError::MalformedPdf(
            "xref stream /W must contain three integers".to_string(),
        ));
    }
    let w0 = nonnegative_usize(widths[0], "xref W[0]")?;
    let w1 = nonnegative_usize(widths[1], "xref W[1]")?;
    let w2 = nonnegative_usize(widths[2], "xref W[2]")?;
    let entry_len = w0
        .checked_add(w1)
        .and_then(|v| v.checked_add(w2))
        .ok_or_else(|| WellfriendError::MalformedPdf("xref entry width overflows".to_string()))?;
    if entry_len == 0 {
        return Err(WellfriendError::MalformedPdf(
            "xref stream entry width cannot be zero".to_string(),
        ));
    }

    let ranges = if let Some(index) = dict.get_array("Index") {
        parse_index_array(index)?
    } else {
        let size = required_positive_usize(dict, "Size")?;
        vec![(0u32, size)]
    };

    let total_entries = ranges.iter().try_fold(0usize, |total, (_, count)| {
        total.checked_add(*count).ok_or_else(|| {
            WellfriendError::ResourceLimit("xref stream entry count overflows".to_string())
        })
    })?;
    if total_entries > MAX_XREF_ENTRIES {
        return Err(WellfriendError::ResourceLimit(format!(
            "xref stream declares {total_entries} entries, exceeding limit {MAX_XREF_ENTRIES}"
        )));
    }
    let required_bytes = total_entries.checked_mul(entry_len).ok_or_else(|| {
        WellfriendError::ResourceLimit("xref stream byte count overflows".to_string())
    })?;
    if required_bytes > raw.len() {
        return Err(WellfriendError::MalformedPdf(
            "xref stream ended before all declared entries".to_string(),
        ));
    }

    let mut entries = Vec::with_capacity(total_entries);
    let mut seen_object_numbers = HashSet::new();
    let mut cursor = 0usize;
    for (start, count) in ranges {
        for relative in 0..count {
            let end = cursor.checked_add(entry_len).ok_or_else(|| {
                WellfriendError::MalformedPdf("xref stream cursor overflows".to_string())
            })?;
            if end > raw.len() {
                return Err(WellfriendError::MalformedPdf(
                    "xref stream ended before all entries were read".to_string(),
                ));
            }
            let entry_bytes = &raw[cursor..end];
            let field0 = if w0 == 0 {
                1
            } else {
                read_big_endian_field(&entry_bytes[0..w0])?
            };
            let field1_start = w0;
            let field2_start = w0 + w1;
            let field1 = read_big_endian_field(&entry_bytes[field1_start..field2_start])?;
            let field2 = read_big_endian_field(&entry_bytes[field2_start..])?;
            let relative = u32::try_from(relative).map_err(|_| {
                WellfriendError::MalformedPdf("xref stream /Index count exceeds u32".to_string())
            })?;
            let object_number = start.checked_add(relative).ok_or_else(|| {
                WellfriendError::MalformedPdf("xref stream object number overflows".to_string())
            })?;
            if !seen_object_numbers.insert(object_number) {
                return Err(WellfriendError::MalformedPdf(format!(
                    "xref stream /Index contains duplicate object {object_number}"
                )));
            }
            match field0 {
                0 => {
                    let generation = u16::try_from(field2).unwrap_or(u16::MAX);
                    entries.push((object_number, generation, XrefEntry::Free));
                }
                1 => {
                    let generation = u16::try_from(field2).map_err(|_| {
                        WellfriendError::MalformedPdf(
                            "xref generation does not fit in u16".to_string(),
                        )
                    })?;
                    entries.push((
                        object_number,
                        generation,
                        XrefEntry::Uncompressed {
                            offset: usize::try_from(field1).map_err(|_| {
                                WellfriendError::MalformedPdf(
                                    "xref offset is too large for this platform".to_string(),
                                )
                            })?,
                        },
                    ));
                }
                2 => {
                    entries.push((
                        object_number,
                        0,
                        XrefEntry::Compressed {
                            stream_obj: u32::try_from(field1).map_err(|_| {
                                WellfriendError::MalformedPdf(
                                    "object stream number does not fit in u32".to_string(),
                                )
                            })?,
                            index: u32::try_from(field2).map_err(|_| {
                                WellfriendError::MalformedPdf(
                                    "object stream index does not fit in u32".to_string(),
                                )
                            })?,
                        },
                    ));
                }
                other => {
                    return Err(WellfriendError::MalformedPdf(format!(
                        "unsupported xref stream entry type {other}"
                    )));
                }
            }
            cursor = end;
        }
    }
    Ok(entries)
}

pub(crate) fn parse_object_stream_data(
    decoded: &[u8],
    n: usize,
    first: usize,
    resolver: Option<&dyn ParserResolver>,
) -> Result<HashMap<u32, (u32, PdfObject)>> {
    if decoded.len() > MAX_OBJECT_STREAM_DECODED_BYTES {
        return Err(WellfriendError::ResourceLimit(format!(
            "object stream decoded to {} bytes, exceeding limit {MAX_OBJECT_STREAM_DECODED_BYTES}",
            decoded.len()
        )));
    }
    if n > MAX_OBJECT_STREAM_OBJECTS {
        return Err(WellfriendError::ResourceLimit(format!(
            "object stream declares {n} objects, exceeding limit {MAX_OBJECT_STREAM_OBJECTS}"
        )));
    }
    if first > decoded.len() {
        return Err(WellfriendError::MalformedPdf(
            "object stream /First exceeds decoded length".to_string(),
        ));
    }
    let header = &decoded[..first];
    let mut pos = 0usize;
    // `n` is the attacker-controlled `/N` count. Each table entry consumes at
    // least one byte of the `first`-byte header (two whitespace-separated
    // integer tokens), so a genuine stream can hold at most `first` entries.
    // Cap the preallocation hint at that bound: a crafted `/N 4000000000` in a
    // tiny stream must not reserve gigabytes before the per-entry loop rejects
    // the truncated header. The loop below still reads exactly `n` entries and
    // errors cleanly once the header runs out of tokens.
    let mut table = Vec::with_capacity(n.min(first));
    let mut seen_object_numbers = HashSet::new();
    for index in 0..n {
        let object_number = read_u64_token(header, &mut pos)?;
        let offset = read_u64_token(header, &mut pos)?;
        let object_number = u32::try_from(object_number).map_err(|_| {
            WellfriendError::MalformedPdf(
                "object stream object number does not fit in u32".to_string(),
            )
        })?;
        if !seen_object_numbers.insert(object_number) {
            // A later copy of an object number is reachable only through an
            // xref entry naming its member index (see `object_stream_member`).
            continue;
        }
        table.push((
            object_number,
            u32::try_from(index).map_err(|_| {
                WellfriendError::MalformedPdf("object stream index does not fit in u32".to_string())
            })?,
            usize::try_from(offset).map_err(|_| {
                WellfriendError::MalformedPdf(
                    "object stream offset is too large for this platform".to_string(),
                )
            })?,
        ));
    }

    let mut objects = HashMap::new();
    for (object_number, index, relative_offset) in table {
        let object_offset = first.checked_add(relative_offset).ok_or_else(|| {
            WellfriendError::MalformedPdf("object stream offset overflows".to_string())
        })?;
        if object_offset >= decoded.len() {
            return Err(WellfriendError::MalformedPdf(format!(
                "object stream offset for object {object_number} exceeds decoded length"
            )));
        }
        let mut parser = PdfParser::with_resolver(decoded, object_offset, resolver)?;
        let object = parser.parse_object()?;
        if objects.insert(object_number, (index, object)).is_some() {
            return Err(WellfriendError::MalformedPdf(format!(
                "object stream contains duplicate object {object_number}"
            )));
        }
    }
    Ok(objects)
}

fn insert_xref_entry(
    xref: &mut crate::fast_hash::ObjectMap<XrefEntry>,
    object_number: u32,
    generation: u16,
    entry: XrefEntry,
) -> Result<()> {
    let len = xref.len();
    if let std::collections::hash_map::Entry::Vacant(slot) = xref.entry((object_number, generation))
    {
        if len >= MAX_XREF_ENTRIES {
            return Err(WellfriendError::ResourceLimit(format!(
                "xref contains more than {MAX_XREF_ENTRIES} entries"
            )));
        }
        slot.insert(entry);
    }
    Ok(())
}

fn metadata_decode_limits() -> crate::filters::DecodeLimits {
    let mut limits = crate::filters::DecodeLimits::default();
    limits.max_decoded_bytes_per_stream = MAX_OBJECT_STREAM_DECODED_BYTES as u64;
    limits.max_decoded_bytes_per_document = MAX_OBJECT_STREAM_DECODED_BYTES as u64;
    limits.scheduler_memory_budget_bytes = MAX_OBJECT_STREAM_DECODED_BYTES as u64;
    limits
}

fn required_integer_array(dict: &PdfDictionary, key: &str) -> Result<Vec<i64>> {
    let array = dict.get_array(key).ok_or_else(|| {
        WellfriendError::MalformedPdf(format!("required dictionary key /{key} is missing"))
    })?;
    let mut values = Vec::with_capacity(array.len());
    for object in array {
        match object {
            PdfObject::Integer(value) => values.push(*value),
            other => {
                return Err(WellfriendError::MalformedPdf(format!(
                    "/{key} array contains {}",
                    other.variant_name()
                )));
            }
        }
    }
    Ok(values)
}

fn parse_index_array(index: &[PdfObject]) -> Result<Vec<(u32, usize)>> {
    if !index.len().is_multiple_of(2) {
        return Err(WellfriendError::MalformedPdf(
            "xref stream /Index must contain pairs".to_string(),
        ));
    }
    let mut ranges = Vec::new();
    for pair in index.chunks(2) {
        let start = pair[0].as_integer().ok_or_else(|| {
            WellfriendError::MalformedPdf("xref /Index start must be an integer".to_string())
        })?;
        let count = pair[1].as_integer().ok_or_else(|| {
            WellfriendError::MalformedPdf("xref /Index count must be an integer".to_string())
        })?;
        if start < 0 || count < 0 {
            return Err(WellfriendError::MalformedPdf(
                "xref /Index values must be nonnegative".to_string(),
            ));
        }
        ranges.push((
            u32::try_from(start).map_err(|_| {
                WellfriendError::MalformedPdf("xref /Index start does not fit in u32".to_string())
            })?,
            usize::try_from(count).map_err(|_| {
                WellfriendError::MalformedPdf("xref /Index count is too large".to_string())
            })?,
        ));
    }
    Ok(ranges)
}

fn read_big_endian_field(bytes: &[u8]) -> Result<u64> {
    if bytes.len() > 8 {
        return Err(WellfriendError::UnsupportedFeature(
            "xref field wider than 64 bits".to_string(),
        ));
    }
    let mut value = 0u64;
    for &byte in bytes {
        value = (value << 8) | u64::from(byte);
    }
    Ok(value)
}

fn optional_offset(dict: &PdfDictionary, key: &str) -> Result<Option<usize>> {
    match dict.get(key) {
        Some(PdfObject::Integer(value)) => {
            if *value < 0 {
                return Err(WellfriendError::MalformedPdf(format!(
                    "/{key} offset cannot be negative"
                )));
            }
            Ok(Some(usize::try_from(*value).map_err(|_| {
                WellfriendError::MalformedPdf(format!("/{key} offset is too large"))
            })?))
        }
        Some(PdfObject::Null) | None => Ok(None),
        Some(other) => Err(WellfriendError::MalformedPdf(format!(
            "/{key} offset must be an integer, got {}",
            other.variant_name()
        ))),
    }
}

fn required_nonnegative_usize(dict: &PdfDictionary, key: &str) -> Result<usize> {
    let value = dict.get_integer(key).ok_or_else(|| {
        WellfriendError::MalformedPdf(format!("required dictionary key /{key} is missing"))
    })?;
    nonnegative_usize(value, key)
}

fn required_positive_usize(dict: &PdfDictionary, key: &str) -> Result<usize> {
    let value = required_nonnegative_usize(dict, key)?;
    if value == 0 {
        return Err(WellfriendError::MalformedPdf(format!(
            "/{key} must be positive"
        )));
    }
    Ok(value)
}

fn nonnegative_usize(value: i64, label: &str) -> Result<usize> {
    if value < 0 {
        return Err(WellfriendError::MalformedPdf(format!(
            "{label} must be nonnegative"
        )));
    }
    usize::try_from(value)
        .map_err(|_| WellfriendError::MalformedPdf(format!("{label} is too large")))
}

/// Offset of `%PDF-` within the first 1024 bytes.
fn header_offset(data: &[u8]) -> Option<usize> {
    let search_len = data.len().min(1024);
    data[..search_len]
        .windows(b"%PDF-".len())
        .position(|window| window == b"%PDF-")
}

const DEFAULT_LENIENT_PDF_VERSION: &str = "1.7";

/// Lenient header check used by the repairing open paths: a missing or
/// unusual `%PDF-` version is accepted with a diagnostic (Poppler continues
/// with "May not be a PDF file"). Strict mode keeps `parse_header_version`.
fn parse_header_version_lenient(data: &[u8], diagnostics: &mut Vec<ParserDiagnostic>) -> String {
    let error = match parse_header_version(data) {
        Ok(version) => return version,
        Err(error) => error,
    };
    let salvaged = header_offset(data).and_then(|offset| {
        let digits: Vec<u8> = data[offset + b"%PDF-".len()..]
            .iter()
            .copied()
            .take_while(|byte| byte.is_ascii_digit() || *byte == b'.')
            .take(3)
            .collect();
        match digits.as_slice() {
            [b'1', b'.', minor] if minor.is_ascii_digit() => {
                Some(String::from_utf8_lossy(&digits).into_owned())
            }
            [b'2', b'.', b'0'] => Some("2.0".to_string()),
            _ => None,
        }
    });
    let version = salvaged.unwrap_or_else(|| DEFAULT_LENIENT_PDF_VERSION.to_string());
    log::warn!("{error}; continuing as PDF {version}");
    diagnostics.push(
        ParserDiagnostic::new(
            ParserSeverity::RecoverableError,
            ParserCategory::Source,
            "pdf_header_version_repaired",
            format!("{error}; continuing as PDF {version}"),
        )
        .with_recovery("accepted the file without a standard %PDF-1.x/2.0 header"),
    );
    version
}

/// When junk precedes `%PDF-` and the file's offsets are relative to the
/// header (Poppler's `moveStart`), drop the junk so xref offsets line up.
/// The bytes are left untouched when the original offsets already work.
fn compensate_header_junk_prefix(
    mut data: Vec<u8>,
    diagnostics: &mut Vec<ParserDiagnostic>,
) -> Vec<u8> {
    let Some(offset) = header_offset(&data).filter(|offset| *offset > 0) else {
        return data;
    };
    // `startxref` lands exactly on an xref table or xref-stream object.
    let startxref_is_exact = |bytes: &[u8]| {
        find_startxref(bytes).is_ok_and(|startxref| {
            let pos = skip_ws_and_comments(bytes, startxref);
            bytes_at(bytes, pos, b"xref") || parse_indirect_object_header(bytes, pos).is_some()
        })
    };
    let xref_chain_reads = |bytes: &[u8]| {
        let mut xref = crate::fast_hash::ObjectMap::default();
        let mut trailer = None;
        let mut visited = HashSet::new();
        find_startxref(bytes)
            .and_then(|startxref| {
                read_xref_chain(bytes, startxref, &mut xref, &mut trailer, &mut visited)
            })
            .is_ok()
            && trailer.is_some()
    };
    let shifted = &data[offset..];
    if startxref_is_exact(&data) || !startxref_is_exact(shifted) || !xref_chain_reads(shifted) {
        return data;
    }
    data.drain(..offset);
    log::warn!("ignored {offset} junk byte(s) before the %PDF- header");
    diagnostics.push(
        ParserDiagnostic::new(
            ParserSeverity::RecoverableError,
            ParserCategory::Source,
            "pdf_header_junk_prefix_skipped",
            format!(
                "{offset} byte(s) before %PDF- were skipped; offsets are relative to the header"
            ),
        )
        .at_offset(0)
        .with_recovery("shifted all file offsets past the junk prefix"),
    );
    data
}

fn parse_header_version(data: &[u8]) -> Result<String> {
    let header_offset = header_offset(data)
        .ok_or_else(|| WellfriendError::MalformedPdf("missing PDF header".to_string()))?;
    let version_start = header_offset + b"%PDF-".len();
    let mut version_end = version_start;
    while let Some(byte) = data.get(version_end).copied() {
        if is_pdf_whitespace(byte) {
            break;
        }
        version_end += 1;
    }
    let version = std::str::from_utf8(&data[version_start..version_end])
        .map_err(|err| WellfriendError::MalformedPdf(format!("PDF version is not UTF-8: {err}")))?;
    let valid = (version.len() == 3
        && version.as_bytes()[0] == b'1'
        && version.as_bytes()[1] == b'.'
        && version.as_bytes()[2].is_ascii_digit())
        || version == "2.0";
    if !valid {
        return Err(WellfriendError::MalformedPdf(format!(
            "unsupported PDF version header {version}"
        )));
    }
    Ok(version.to_string())
}

fn find_startxref(data: &[u8]) -> Result<usize> {
    let marker = b"startxref";
    let marker_pos = rfind_marker_accelerated(data, marker)
        .ok_or_else(|| WellfriendError::MalformedPdf("missing startxref".to_string()))?;
    let mut pos = marker_pos + marker.len();
    pos = skip_ws_and_comments(data, pos);
    let offset = read_u64_token(data, &mut pos)?;
    usize::try_from(offset)
        .map_err(|_| WellfriendError::MalformedPdf("startxref is too large".to_string()))
}

fn find_startxref_from_source(source: &PdfSource) -> Result<usize> {
    let limit = source.len().min(STREAMING_TAIL_READ_LIMIT);
    let mut read_len = limit.min(STREAMING_INITIAL_TAIL_READ);
    loop {
        let tail = source.read_tail(read_len)?;
        match find_startxref(&tail) {
            Ok(offset) => return Ok(offset),
            Err(error) => {
                if read_len >= limit {
                    return Err(error);
                }
            }
        }
        read_len = read_len.saturating_mul(2).min(limit);
    }
}

/// Same accepted syntax as `u64::from_str` (optional `+`, ASCII digits, no
/// overflow), parsed in place without allocating the token.
fn read_u64_token(data: &[u8], pos: &mut usize) -> Result<u64> {
    let token = read_token(data, pos)?;
    let digits = token.strip_prefix(b"+").unwrap_or(token);
    if digits.is_empty() {
        return Err(WellfriendError::ParseError(
            "invalid unsigned integer: cannot parse integer from empty string".to_string(),
        ));
    }
    let mut value = 0u64;
    for &byte in digits {
        if !byte.is_ascii_digit() {
            return Err(WellfriendError::ParseError(
                "invalid unsigned integer: invalid digit found in string".to_string(),
            ));
        }
        value = value
            .checked_mul(10)
            .and_then(|value| value.checked_add(u64::from(byte - b'0')))
            .ok_or_else(|| {
                WellfriendError::ParseError(
                    "invalid unsigned integer: number too large to fit in target type".to_string(),
                )
            })?;
    }
    Ok(value)
}

fn read_token<'a>(data: &'a [u8], pos: &mut usize) -> Result<&'a [u8]> {
    *pos = skip_ws_and_comments(data, *pos);
    let start = *pos;
    while let Some(byte) = data.get(*pos).copied() {
        if is_pdf_whitespace(byte) || is_delimiter(byte) {
            break;
        }
        *pos += 1;
    }
    if *pos == start {
        return Err(WellfriendError::ParseError(
            "expected token while reading PDF bytes".to_string(),
        ));
    }
    Ok(&data[start..*pos])
}

fn skip_ws_and_comments(data: &[u8], mut pos: usize) -> usize {
    loop {
        while matches!(data.get(pos), Some(byte) if is_pdf_whitespace(*byte)) {
            pos += 1;
        }
        if data.get(pos).copied() == Some(b'%') {
            while let Some(byte) = data.get(pos).copied() {
                pos += 1;
                if byte == b'\r' || byte == b'\n' {
                    break;
                }
            }
        } else {
            break;
        }
    }
    pos
}

fn bytes_at(data: &[u8], pos: usize, bytes: &[u8]) -> bool {
    data.get(pos..pos + bytes.len())
        .is_some_and(|slice| slice == bytes)
}

fn is_pdf_whitespace(byte: u8) -> bool {
    matches!(byte, 0x00 | b'\t' | b'\n' | 0x0C | b'\r' | b' ')
}

fn is_delimiter(byte: u8) -> bool {
    matches!(
        byte,
        b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
    )
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};

    use super::*;

    #[test]
    fn xxh64_matches_reference_vectors() {
        assert_eq!(xxh64(b"", 0), 0xEF46_DB37_51D8_E999);
        assert_eq!(xxh64(b"abc", 0), 0x44BC_2CF5_AD77_0999);
        // Exercises the 32-byte stripe, 8-byte, 4-byte and tail paths.
        let long: Vec<u8> = (0u8..=100).collect();
        assert_ne!(xxh64(&long, 0), xxh64(&long[..100], 0));
        assert_eq!(xxh64(&long, 7), xxh64(&long.clone(), 7));
    }

    #[test]
    fn retained_tint_lookup_does_not_materialize_file_backed_pdf() {
        use crate::render::parameter_dictionary::tests::{bytes_with_objects, numbers, reference};
        let function = PdfObject::Dictionary(dict(&[
            ("FunctionType", PdfObject::Integer(2)),
            ("Domain", numbers(&[0.0, 1.0])),
            ("C0", numbers(&[0.0])),
            ("C1", numbers(&[1.0])),
            ("N", PdfObject::Integer(1)),
        ]));
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("retained-tint.pdf");
        fs::write(&path, bytes_with_objects(&[function])).unwrap();
        let reader = PdfReader::from_path(&path).unwrap();
        let PdfSource::File(source) = &reader.source else {
            panic!("expected range-backed reader")
        };
        assert!(source.raw_cache.get().is_none());
        let space = PdfObject::Array(vec![
            PdfObject::Name("Separation".into()),
            PdfObject::Name("Ink".into()),
            PdfObject::Name("DeviceGray".into()),
            reference(4),
        ]);
        for input in [0.25, 0.75, 0.25] {
            assert!(matches!(
                crate::render::colorspace::resolve_named_color(&space, &[input], 1.0, &reader),
                crate::render::colorspace::NamedColor::Color(_)
            ));
        }
        assert!(source.raw_cache.get().is_none());
    }

    #[test]
    fn incremental_definition_inventory_tracks_rewritten_object_stream_containers() {
        // Unit-level xref comparison, not an executed compressed-PDF corpus.
        let mut before = PdfReader::from_bytes(tiny_pdf()).unwrap();
        let mut after = PdfReader::from_bytes(tiny_pdf()).unwrap();
        for reader in [&mut before, &mut after] {
            reader
                .xref
                .insert((9, 0), XrefEntry::Uncompressed { offset: 10 });
            reader.xref.insert(
                (13, 0),
                XrefEntry::Compressed {
                    stream_obj: 9,
                    index: 0,
                },
            );
        }
        after
            .xref
            .insert((9, 0), XrefEntry::Uncompressed { offset: 20 });
        assert_eq!(
            after.incremental_definition_ids_since(&before).unwrap(),
            vec![(9, 0), (13, 0)]
        );
    }

    #[test]
    fn incremental_definition_inventory_rejects_changed_prefix_and_removed_ids() {
        let input = tiny_pdf();
        let before = PdfReader::from_bytes(input.clone()).unwrap();
        let mut changed = input;
        changed[7] = b'6';
        let after = PdfReader::from_bytes(changed).unwrap();
        assert!(after.incremental_definition_ids_since(&before).is_err());
        let mut after = PdfReader::from_bytes(tiny_pdf()).unwrap();
        after.xref.insert((1, 0), XrefEntry::Free);
        assert!(after.incremental_definition_ids_since(&before).is_err());
    }

    #[test]
    fn incremental_definition_inventory_observes_cancellation() {
        let before = PdfReader::from_bytes(tiny_pdf()).unwrap();
        let after = PdfReader::from_bytes(tiny_pdf()).unwrap();
        let token = crate::cancel::CancelToken::new();
        token.cancel();
        assert!(matches!(
            token.scope(|| after.incremental_definition_ids_since(&before)),
            Err(WellfriendError::Cancelled(_))
        ));
    }

    fn dict(entries: &[(&str, PdfObject)]) -> PdfDictionary {
        PdfDictionary::new(
            entries
                .iter()
                .map(|(key, value)| ((*key).to_string(), value.clone()))
                .collect::<BTreeMap<_, _>>(),
        )
    }

    fn tiny_pdf() -> Vec<u8> {
        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.7\n\n");
        let obj1 = pdf.len();
        pdf.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n\n");
        let obj2 = pdf.len();
        pdf.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Count 0 /Kids [] >>\nendobj\n\n");
        let xref = pdf.len();
        pdf.extend_from_slice(
            format!(
                "xref\n0 3\n0000000000 65535 f\n{obj1:010} 00000 n\n{obj2:010} 00000 n\ntrailer\n<< /Size 3 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n"
            )
            .as_bytes(),
        );
        pdf
    }

    /// A classic-xref PDF from raw object bodies (`N 0 obj` / `endobj` added).
    fn pdf_from_object_bodies(header: &[u8], objects: &[&[u8]]) -> Vec<u8> {
        let mut pdf = header.to_vec();
        let mut offsets = Vec::new();
        for (index, body) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend_from_slice(format!("{} 0 obj\n", index + 1).as_bytes());
            pdf.extend_from_slice(body);
            pdf.extend_from_slice(b"\nendobj\n");
        }
        let xref = pdf.len();
        pdf.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
        );
        for offset in offsets {
            pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        pdf
    }

    fn content_range_bytes(reader: &PdfReader, number: u32) -> Option<Vec<u8>> {
        let mut range = reader.content_stream_range(number, 0).unwrap()?;
        let mut out = Vec::new();
        range.reader.read_to_end(&mut out).unwrap();
        Some(out)
    }

    #[test]
    fn content_stream_fast_path_corrects_wrong_length() {
        let body = b"BT /F1 12 Tf (Hello) Tj ET";
        for declared in [5usize, body.len(), body.len() + 40] {
            let stream = format!(
                "<< /Length {declared} >>\nstream\n{}\nendstream",
                std::str::from_utf8(body).unwrap()
            );
            let pdf = pdf_from_object_bodies(
                b"%PDF-1.7\n",
                &[
                    b"<< /Type /Catalog /Pages 2 0 R >>",
                    b"<< /Type /Pages /Count 0 /Kids [] >>",
                    stream.as_bytes(),
                    b"<< /Filler true >>",
                ],
            );
            let reader = PdfReader::from_bytes(pdf).unwrap();
            assert_eq!(
                content_range_bytes(&reader, 3).as_deref(),
                Some(&body[..]),
                "declared /Length {declared}"
            );
        }
    }

    #[test]
    fn self_referential_stream_length_does_not_recurse() {
        let pdf = pdf_from_object_bodies(
            b"%PDF-1.7\n",
            &[
                b"<< /Type /Catalog /Pages 2 0 R >>",
                b"<< /Type /Pages /Count 0 /Kids [] >>",
                b"<< /Length 3 0 R >>\nstream\nq Q\nendstream",
            ],
        );
        let reader = PdfReader::from_bytes(pdf).unwrap();
        let object = reader.get_object(3, 0).unwrap();
        let (_, raw) = object.as_stream().unwrap();
        assert_eq!(raw, &b"q Q"[..]);
        assert_eq!(
            content_range_bytes(&reader, 3).as_deref(),
            Some(&b"q Q"[..])
        );
    }

    #[test]
    fn missing_or_unusual_header_version_is_accepted_leniently() {
        let objects: [&[u8]; 2] = [
            b"<< /Type /Catalog /Pages 2 0 R >>",
            b"<< /Type /Pages /Count 0 /Kids [] >>",
        ];
        for (header, version) in [
            (&b""[..], "1.7"),
            (&b"%PDF-1.x\n"[..], "1.7"),
            (&b"%PDF-1.4abc\n"[..], "1.4"),
        ] {
            let pdf = pdf_from_object_bodies(header, &objects);
            assert!(PdfReader::from_bytes_strict(pdf.clone()).is_err());
            let reader = PdfReader::from_bytes(pdf).unwrap();
            assert_eq!(reader.version(), version);
            assert!(reader
                .parser_diagnostics()
                .iter()
                .any(|diagnostic| diagnostic.code == "pdf_header_version_repaired"));
            assert_eq!(reader.root_reference(), Some((1, 0)));
        }
    }

    #[test]
    fn junk_before_header_is_compensated() {
        let mut pdf = b"Content-Type: application/pdf\r\nX-Junk: yes\r\n\r\n".to_vec();
        pdf.extend_from_slice(&tiny_pdf());
        let reader = PdfReader::from_bytes(pdf).unwrap();
        assert!(reader
            .parser_diagnostics()
            .iter()
            .any(|diagnostic| diagnostic.code == "pdf_header_junk_prefix_skipped"));
        assert!(reader.file_bytes().starts_with(b"%PDF-1.7"));
        assert_recovered_catalog_reader(&reader);
        let pages = reader.get_and_resolve(2, 0).unwrap();
        assert_eq!(pages.as_dict().unwrap().get_name("Type"), Some("Pages"));
    }

    fn assert_recovered_catalog_reader(reader: &PdfReader) {
        let root = reader.get_and_resolve(1, 0).unwrap();
        assert_eq!(root.as_dict().unwrap().get_name("Type"), Some("Catalog"));
    }

    #[test]
    fn ordinary_object_cache_reuses_revision_local_parse() {
        let reader = PdfReader::from_bytes(tiny_pdf()).unwrap();
        assert_eq!(reader.object_cache_metrics().entries, 0);
        let first = reader.get_object(1, 0).unwrap();
        let after_first = reader.object_cache_metrics();
        assert_eq!(after_first.misses, 1);
        assert_eq!(after_first.hits, 0);
        assert_eq!(after_first.entries, 1);
        let second = reader.get_object(1, 0).unwrap();
        let after_second = reader.object_cache_metrics();
        assert_eq!(first, second);
        assert_eq!(after_second.misses, 1);
        assert_eq!(after_second.hits, 1);
        assert_eq!(after_second.entries, 1);
    }

    #[test]
    fn parser_diagnostics_are_lazy_but_preserve_report_contents() {
        let reader = PdfReader::from_bytes(tiny_pdf()).unwrap();
        assert!(reader.diagnostics.get().is_none());
        let first = reader.parser_diagnostics().to_vec();
        assert!(reader.diagnostics.get().is_some());
        assert_eq!(reader.parser_diagnostics(), first.as_slice());
    }

    fn remove_startxref(mut pdf: Vec<u8>) -> Vec<u8> {
        let marker = pdf
            .windows(b"startxref".len())
            .rposition(|window| window == b"startxref")
            .expect("test PDF has startxref");
        pdf.truncate(marker);
        pdf.extend_from_slice(b"%%EOF\n");
        pdf
    }

    fn wrong_startxref(pdf: Vec<u8>) -> Vec<u8> {
        let marker = pdf
            .windows(b"startxref".len())
            .rposition(|window| window == b"startxref")
            .expect("test PDF has startxref");
        let mut out = pdf[..marker + b"startxref".len()].to_vec();
        out.extend_from_slice(b"\n999999\n%%EOF\n");
        out
    }

    fn remove_xref_and_trailer(mut pdf: Vec<u8>) -> Vec<u8> {
        let marker = pdf
            .windows(b"xref".len())
            .position(|window| window == b"xref")
            .expect("test PDF has xref");
        pdf.truncate(marker);
        pdf.extend_from_slice(b"%%EOF\n");
        pdf
    }

    fn assert_recovered_catalog(pdf: Vec<u8>) {
        let reader = PdfReader::from_bytes(pdf).unwrap();
        assert_eq!(reader.root_reference(), Some((1, 0)));
        let root = reader.get_and_resolve(1, 0).unwrap();
        let root_dict = root.as_dict().unwrap();
        assert_eq!(root_dict.get_name("Type"), Some("Catalog"));
    }

    #[test]
    fn parses_xref_stream_entries_from_widths() {
        let dict = dict(&[
            (
                "W",
                PdfObject::Array(vec![
                    PdfObject::Integer(1),
                    PdfObject::Integer(2),
                    PdfObject::Integer(1),
                ]),
            ),
            (
                "Index",
                PdfObject::Array(vec![PdfObject::Integer(1), PdfObject::Integer(2)]),
            ),
        ]);
        let raw = [1, 0, 42, 0, 2, 0, 5, 3];
        let entries = parse_xref_stream_entries(&dict, &raw).unwrap();
        assert_eq!(
            entries,
            vec![
                (1, 0, XrefEntry::Uncompressed { offset: 42 }),
                (
                    2,
                    0,
                    XrefEntry::Compressed {
                        stream_obj: 5,
                        index: 3
                    }
                )
            ]
        );
    }

    #[test]
    fn classic_xref_tolerates_overlarge_free_generation() {
        let data = b"xref
0 2
0000000000 65536 f
0000000015 00000 n
trailer
<< /Size 2 /Root 1 0 R >>
";
        let mut xref = crate::fast_hash::ObjectMap::default();

        read_classic_xref(data, 0, &mut xref).unwrap();

        assert!(matches!(xref.get(&(0, u16::MAX)), Some(XrefEntry::Free)));
        assert!(matches!(
            xref.get(&(1, 0)),
            Some(XrefEntry::Uncompressed { offset: 15 })
        ));
    }

    #[test]
    fn classic_xref_admits_the_policy_maximum_and_no_more() {
        let mut xref = crate::fast_hash::ObjectMap::default();
        let within = b"xref\n0 1000000\ntrailer\n";
        // The subsection's size is checked before its entries are read.
        let error = read_classic_xref(within, 0, &mut xref).unwrap_err().to_string();
        assert!(!error.contains("beyond the remaining limit"), "{error}");
        let mut xref = crate::fast_hash::ObjectMap::default();
        let beyond = b"xref\n0 1000001\ntrailer\n";
        let error = read_classic_xref(beyond, 0, &mut xref).unwrap_err().to_string();
        assert!(error.contains("beyond the remaining limit"), "{error}");
    }

    #[test]
    fn xref_section_repairs_forward_classic_xref_offset() {
        let mut data = vec![b' '; 192];
        let xref_offset = 64usize;
        let xref = b"xref
0 2
0000000000 65535 f
0000000015 00000 n
trailer
<< /Size 2 /Root 1 0 R >>
";
        data[xref_offset..xref_offset + xref.len()].copy_from_slice(xref);
        let mut xref_map = crate::fast_hash::ObjectMap::default();

        read_xref_section(&data, xref_offset - 40, &mut xref_map).unwrap();

        assert!(matches!(
            xref_map.get(&(1, 0)),
            Some(XrefEntry::Uncompressed { offset: 15 })
        ));
    }

    #[test]
    fn reader_repairs_bad_uncompressed_xref_offsets() {
        let mut pdf = tiny_pdf();
        let obj2 = pdf
            .windows(b"2 0 obj".len())
            .position(|window| window == b"2 0 obj")
            .unwrap();
        let old = format!("{obj2:010}");
        let bad = format!("{:010}", obj2 - 1);
        let text = String::from_utf8(pdf).unwrap().replace(&old, &bad);
        pdf = text.into_bytes();

        let reader = PdfReader::from_bytes(pdf).unwrap();

        assert!(matches!(
            reader.get_object(2, 0).unwrap(),
            PdfObject::Dictionary(_)
        ));
    }

    #[test]
    fn reader_recovers_when_startxref_is_missing_but_trailer_exists() {
        assert_recovered_catalog(remove_startxref(tiny_pdf()));
    }

    #[test]
    fn reader_recovers_when_startxref_points_beyond_eof() {
        assert_recovered_catalog(wrong_startxref(tiny_pdf()));
    }

    #[test]
    fn reader_synthesizes_trailer_from_object_scan_when_trailer_is_missing() {
        assert_recovered_catalog(remove_xref_and_trailer(tiny_pdf()));
    }

    #[test]
    fn xref_stream_tolerates_overlarge_free_generation() {
        let dict = dict(&[
            (
                "W",
                PdfObject::Array(vec![
                    PdfObject::Integer(1),
                    PdfObject::Integer(1),
                    PdfObject::Integer(3),
                ]),
            ),
            (
                "Index",
                PdfObject::Array(vec![PdfObject::Integer(0), PdfObject::Integer(1)]),
            ),
        ]);
        let raw = [0, 0, 1, 0, 0];

        let entries = parse_xref_stream_entries(&dict, &raw).unwrap();

        assert_eq!(entries, vec![(0, u16::MAX, XrefEntry::Free)]);
    }

    #[test]
    fn xref_stream_rejects_overlapping_index_ranges() {
        let dict = dict(&[
            (
                "W",
                PdfObject::Array(vec![
                    PdfObject::Integer(1),
                    PdfObject::Integer(1),
                    PdfObject::Integer(1),
                ]),
            ),
            (
                "Index",
                PdfObject::Array(vec![
                    PdfObject::Integer(1),
                    PdfObject::Integer(2),
                    PdfObject::Integer(2),
                    PdfObject::Integer(1),
                ]),
            ),
        ]);
        let raw = [1, 10, 0, 1, 20, 0, 1, 30, 0];

        let err = parse_xref_stream_entries(&dict, &raw).unwrap_err();

        assert!(err
            .to_string()
            .contains("xref stream /Index contains duplicate object 2"));
    }

    #[test]
    fn parses_object_stream_data_by_object_number() {
        let decoded = b"10 0 11 5 true /Name";
        let objects = parse_object_stream_data(decoded, 2, 10, None).unwrap();
        assert_eq!(objects.get(&10).unwrap().1, PdfObject::Boolean(true));
        assert_eq!(
            objects.get(&11).unwrap().1,
            PdfObject::Name("Name".to_string())
        );
    }

    #[test]
    fn object_stream_keeps_first_copy_of_duplicate_object_numbers() {
        let decoded = b"10 0 10 5 true /Name";

        let objects = parse_object_stream_data(decoded, 2, 10, None).unwrap();

        assert_eq!(objects.len(), 1);
        assert_eq!(objects.get(&10).unwrap(), &(0, PdfObject::Boolean(true)));
    }

    #[test]
    fn object_stream_cache_replacement_still_enforces_aggregate_budget() {
        let object_map = |start: u32, count: u32| {
            (start..start + count)
                .map(|number| (number, (0, Arc::new(PdfObject::Null))))
                .collect::<HashMap<_, _>>()
        };
        let mut cache = BoundedObjectStreamCache::new(4);
        cache.max_objects = 3;
        cache.insert(1, object_map(10, 2));
        cache.insert(2, object_map(20, 1));

        cache.insert(2, object_map(30, 3));

        assert!(!cache.contains_key(&1));
        assert!(cache.contains_key(&2));
        assert_eq!(cache.total_objects, 3);
    }

    #[test]
    fn object_stream_huge_n_does_not_allocate_or_panic() {
        // A crafted object stream declaring a colossal /N count in a tiny
        // buffer must NOT preallocate gigabytes (OOM) — the capacity hint is
        // bounded by the header length — and must return a clean error once
        // the header runs out of tokens. Regression for the unbounded
        // `Vec::with_capacity(n)` allocation (fuzz finding: ObjStm /N OOM).
        let decoded = b"10 0 true";
        let result = parse_object_stream_data(decoded, usize::MAX, 5, None);
        assert!(
            result.is_err(),
            "huge /N over a short header must error, not allocate or panic"
        );
    }

    #[test]
    fn repair_scan_ignores_object_like_bytes_inside_streams() {
        let data = b"%PDF-1.7
1 0 obj
<< /Type /Catalog /Pages 2 0 R >>
endobj
2 0 obj
<< /Type /Pages /Count 0 /Kids [] >>
endobj
3 0 obj
<< /Length 42 >>
stream
9 0 obj
<< /Type /Catalog /Pages 99 0 R >>
endobj
endstream
endobj
%%EOF
";

        let scanned = scan_indirect_object_headers(data);

        assert!(scanned.contains_key(&(1, 0)));
        assert!(scanned.contains_key(&(2, 0)));
        assert!(scanned.contains_key(&(3, 0)));
        assert!(!scanned.contains_key(&(9, 0)));
    }
}
