//! Git sources for `fox`: resolving commits, hashing their trees with
//! BLAKE3, exporting them for hermetic builds, fetching repositories and
//! checking SSH-signed release tags.
//!
//! A fox package release is a git commit. Git names objects by SHA-1, which
//! is not trusted on its own, so every source is also identified by a
//! BLAKE3 hash of the commit's contents in a format defined here,
//! `fox-tree/1`. The same hash recognizes mirrors of a repository on other
//! hosts as the same source, and it is what attestations record as
//! `tree_blake3`.
//!
//! Repositories are read with [`gix`](https://crates.io/crates/gix), the
//! pure-Rust git implementation. [`fetch()`] mirrors a remote into a local
//! bare cache, and the [`tag`] module reads release tags and verifies their
//! SSH signatures. `https://` remotes and [`download_blob`] use one ureq and
//! rustls client, built for every target including Redox; its failures are
//! [`HttpError`]s.
//!
//! # The `fox-tree/1` hash
//!
//! The hash covers every non-tree entry reachable from the commit's root
//! tree (git stores no empty directories). Entries are taken in ascending
//! byte order of their full path (components joined with `/`), not in git's
//! tree order. The hashed bytes are the 11 bytes `fox-tree/1\0`, then for
//! each entry:
//!
//! | Field | Bytes |
//! | --- | --- |
//! | kind | one byte: `f` file (`100644`, and the historical `100664`), `x` executable file (`100755`), `l` symlink (`120000`), `c` submodule commit (`160000`) |
//! | path length | 8 bytes, little-endian |
//! | path | the path bytes |
//! | content length | 8 bytes, little-endian |
//! | content | the blob contents (for a symlink, its target; for a submodule, the raw bytes of the commit id it pins) |
//!
//! Every field has an explicit length, so two different trees cannot encode
//! to the same bytes. Modes other than the four above do not occur in git
//! trees and are rejected.
//!
//! The fixed fields are little-endian `simple_endian` wire records
//! (`#[derive(Endianize)]` with `#[endian(le)]`), serialized through its
//! allocation-free `no_std` slice codec: the 9-byte kind/path-length header
//! is packed so the two fields stay adjacent, and the content length is its
//! own 8-byte record. Literal-byte fixtures pin both encodings.
//!
//! # Export
//!
//! [`Repository::export`] writes a commit's tree into an empty directory and
//! returns its `fox-tree/1` hash, computed from the same object reads. Files
//! get mode `0644` or `0755`, symlinks are recreated, and submodules become
//! empty directories, as in a clone without `--recurse-submodules`. Path
//! components that are empty, `.`, `..`, `.git` (in any case) or contain
//! `/`, `\` or NUL are refused, so a hostile tree cannot write outside the
//! directory or plant git metadata in it.
//!
//! # Examples
//!
//! ```no_run
//! use fox_git::Repository;
//! use std::path::Path;
//!
//! let repo = Repository::discover(Path::new("."))?;
//! let commit = repo.resolve("HEAD")?;
//! let export = repo.export(&commit, Path::new("/tmp/fox-src"))?;
//! println!("{} tree_blake3 {}", commit.id(), export.tree_blake3);
//! # Ok::<(), fox_git::GitError>(())
//! ```

#![deny(missing_docs)]
#![forbid(unsafe_code)]

pub mod download;
mod fetch;
mod http;
pub mod tag;

pub use download::{DownloadError, download_blob};
pub use fetch::fetch;
pub use http::HttpError;
pub use tag::{SignatureFormat, Tag, TagSigner, tag_version};

use std::fs;
use std::io;
use std::mem::{offset_of, size_of};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use fox_core::Blake3Digest;
use gix::ObjectId;
use gix::bstr::{BStr, BString, ByteSlice};
use gix::object::tree::EntryKind;
use simple_endian::{Endianize, FromSlice};

/// Bytes hashed before the first entry.
const TREE_CONTEXT: &[u8] = b"fox-tree/1\0";

/// Why a repository operation failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum GitError {
    /// No repository was found at or above the path.
    #[error("no git repository at or above {}", path.display())]
    Discover {
        /// Where the search started.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: Box<gix::Error>,
    },
    /// The repository could not be opened.
    #[error("cannot open git repository {}", path.display())]
    Open {
        /// The repository path.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: Box<gix::Error>,
    },
    /// A revision did not resolve to a commit.
    #[error("cannot resolve {rev:?} to a commit")]
    Resolve {
        /// The revision.
        rev: String,
        /// The underlying error.
        #[source]
        source: Box<gix::Error>,
    },
    /// An object could not be read or decoded.
    #[error("cannot read git object {id}")]
    Object {
        /// The object id.
        id: ObjectId,
        /// The underlying error.
        #[source]
        source: Box<gix::Error>,
    },
    /// A tree entry has a path component that is unsafe to export.
    #[error("tree entry {path:?} has an unsafe path component")]
    UnsafePath {
        /// The entry path, lossily decoded.
        path: String,
    },
    /// The export directory exists and is not empty.
    #[error("export directory {} is not empty", path.display())]
    ExportNotEmpty {
        /// The directory.
        path: PathBuf,
    },
    /// The tags could not be listed.
    #[error("cannot list tags")]
    References {
        /// The underlying error.
        #[source]
        source: Box<gix::Error>,
    },
    /// Cloning or fetching a remote failed.
    #[error("cannot fetch {url}")]
    Fetch {
        /// The URL.
        url: String,
        /// The underlying error.
        #[source]
        source: Box<gix::Error>,
    },
    /// A tag object names a different tag than the ref it was found under.
    #[error("tag {tag} holds a tag object for {object_name:?}")]
    TagName {
        /// The ref's tag name.
        tag: String,
        /// The name inside the object.
        object_name: String,
    },
    /// A tag object does not point directly at the commit it resolves to.
    #[error("tag {tag} does not point directly at a commit")]
    TagTarget {
        /// The tag.
        tag: String,
    },
    /// A tag has no SSH signature.
    #[error("tag {tag} has no SSH signature")]
    TagUnsigned {
        /// The tag.
        tag: String,
    },
    /// A tag's SSH signature block cannot be decoded.
    #[error("tag {tag} has a malformed SSH signature")]
    TagSignatureFormat {
        /// The tag.
        tag: String,
        /// The underlying error.
        #[source]
        source: ssh_key::Error,
    },
    /// A tag is signed by (or would be signed with) a key that is not
    /// Ed25519.
    #[error("tag {tag} is not signed by an Ed25519 key")]
    TagKey {
        /// The tag.
        tag: String,
        /// The underlying error.
        #[source]
        source: fox_core::trust::AuthorKeyError,
    },
    /// A tag is SSH-signed, but by none of the keys allowed to sign it.
    #[error("tag {tag} is signed by {fingerprint}, which may not sign it")]
    TagSignerNotAllowed {
        /// The tag.
        tag: String,
        /// The `SHA256:` fingerprint of the signing key.
        fingerprint: String,
    },
    /// A tag's SSH signature is not valid for the key.
    #[error("tag {tag} has no valid signature by the expected key")]
    TagSignature {
        /// The tag.
        tag: String,
        /// The underlying error.
        #[source]
        source: ssh_key::Error,
    },
    /// A tag field cannot be written into a tag object.
    #[error("the tag {field} cannot be written into a tag object")]
    TagField {
        /// `tagger` or `message`.
        field: &'static str,
    },
    /// Signing failed.
    #[error("cannot sign the tag")]
    Sign {
        /// The underlying error.
        #[source]
        source: ssh_key::Error,
    },
    /// An object or ref could not be written.
    #[error("cannot write {what}")]
    Write {
        /// What was being written.
        what: String,
        /// The underlying error.
        #[source]
        source: Box<gix::Error>,
    },
    /// Writing the exported tree failed.
    #[error("cannot write {}", path.display())]
    Export {
        /// The path being written.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
}

/// A local git repository.
#[derive(Debug)]
pub struct Repository {
    inner: gix::Repository,
}

/// A resolved commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit {
    id: ObjectId,
    tree: ObjectId,
    time: i64,
}

impl Commit {
    /// The full hex commit id.
    pub fn id(&self) -> String {
        self.id.to_string()
    }

    /// Committer time, in seconds since the Unix epoch. Builds use it as
    /// `SOURCE_DATE_EPOCH`.
    pub fn committer_time(&self) -> i64 {
        self.time
    }
}

/// The result of [`Repository::export`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeExport {
    /// The `fox-tree/1` hash of the exported tree.
    pub tree_blake3: Blake3Digest,
    /// Number of entries written (files, symlinks and submodule
    /// directories).
    pub entries: usize,
}

/// The kind of a non-tree entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    File,
    Executable,
    Symlink,
    Submodule,
}

impl Kind {
    fn tag(self) -> u8 {
        match self {
            Self::File => b'f',
            Self::Executable => b'x',
            Self::Symlink => b'l',
            Self::Submodule => b'c',
        }
    }
}

/// One entry of a flattened tree.
struct Entry {
    path: BString,
    kind: Kind,
    id: ObjectId,
}

impl Repository {
    /// Finds the repository containing `path`, searching upwards.
    ///
    /// # Errors
    ///
    /// [`GitError::Discover`] if there is none.
    pub fn discover(path: &Path) -> Result<Self, GitError> {
        gix::discover(path)
            .map(|inner| Self { inner })
            .map_err(|source| GitError::Discover {
                path: path.to_path_buf(),
                source: Box::new(source),
            })
    }

    /// Opens the repository at `path` (a work tree or a bare repository).
    ///
    /// # Errors
    ///
    /// [`GitError::Open`] if it is not a repository.
    pub fn open(path: &Path) -> Result<Self, GitError> {
        gix::open(path)
            .map(|inner| Self { inner })
            .map_err(|source| GitError::Open {
                path: path.to_path_buf(),
                source: Box::new(source),
            })
    }

    /// The work tree, unless the repository is bare.
    pub fn workdir(&self) -> Option<&Path> {
        self.inner.workdir()
    }

    /// The URL of the `origin` remote, if there is one.
    pub fn origin_url(&self) -> Option<String> {
        let remote = self.inner.find_remote("origin").ok()?;
        let url = remote.url(gix::remote::Direction::Fetch)?;
        Some(url.to_bstring().to_str_lossy().into_owned())
    }

    /// Resolves `rev` (a branch, tag, commit id or any revision git
    /// accepts) to a commit, peeling annotated tags.
    ///
    /// # Errors
    ///
    /// [`GitError::Resolve`] if it names nothing or something that is not
    /// a commit.
    pub fn resolve(&self, rev: &str) -> Result<Commit, GitError> {
        let resolve_error = |source| GitError::Resolve {
            rev: rev.to_owned(),
            source: Box::new(source),
        };
        let commit = self
            .inner
            .rev_parse_single(rev)
            .and_then(|id| id.object())
            .and_then(|object| object.peel_to_commit())
            .map_err(resolve_error)?;
        let tree = commit.tree_id().map_err(resolve_error)?.detach();
        let time = commit.time().map_err(resolve_error)?.seconds;
        Ok(Commit {
            id: commit.id,
            tree,
            time,
        })
    }

    /// The `fox-tree/1` hash of `commit`'s tree.
    ///
    /// # Errors
    ///
    /// [`GitError::Object`] if an object cannot be read, and
    /// [`GitError::UnsafePath`] for path components [`Repository::export`]
    /// would refuse, so a tree that hashes can also be exported.
    pub fn tree_blake3(&self, commit: &Commit) -> Result<Blake3Digest, GitError> {
        let entries = self.flatten(commit.tree)?;
        let mut hasher = TreeHasher::new();
        for entry in &entries {
            let content = self.content(entry)?;
            hasher.add(entry, &content);
        }
        Ok(hasher.finish())
    }

    /// Writes `commit`'s tree into `dest`, which must be missing or an
    /// empty directory, and returns its `fox-tree/1` hash.
    ///
    /// # Errors
    ///
    /// [`GitError::ExportNotEmpty`] if `dest` has contents,
    /// [`GitError::UnsafePath`] for an unsafe path component,
    /// [`GitError::Object`] if an object cannot be read and
    /// [`GitError::Export`] if writing fails.
    pub fn export(&self, commit: &Commit, dest: &Path) -> Result<TreeExport, GitError> {
        prepare_dest(dest)?;
        let entries = self.flatten(commit.tree)?;
        let mut hasher = TreeHasher::new();
        for entry in &entries {
            let content = self.content(entry)?;
            hasher.add(entry, &content);
            write_entry(dest, entry, &content)?;
        }
        Ok(TreeExport {
            tree_blake3: hasher.finish(),
            entries: entries.len(),
        })
    }

    /// Lists every non-tree entry under `tree`, sorted by full path.
    fn flatten(&self, tree: ObjectId) -> Result<Vec<Entry>, GitError> {
        let mut entries = Vec::new();
        let mut pending = vec![(BString::default(), tree)];
        while let Some((prefix, id)) = pending.pop() {
            let object = self.find(id)?;
            let tree = object.into_tree();
            let decoded = tree.decode().map_err(|source| GitError::Object {
                id,
                source: Box::new(source),
            })?;
            for item in &decoded.entries {
                let path = join(prefix.as_bstr(), item.filename);
                if !is_safe_component(item.filename) {
                    return Err(GitError::UnsafePath {
                        path: path.to_str_lossy().into_owned(),
                    });
                }
                let id = item.oid.to_owned();
                let kind = match item.mode.kind() {
                    EntryKind::Tree => {
                        pending.push((path, id));
                        continue;
                    }
                    EntryKind::Blob => Kind::File,
                    EntryKind::BlobExecutable => Kind::Executable,
                    EntryKind::Link => Kind::Symlink,
                    EntryKind::Commit => Kind::Submodule,
                };
                entries.push(Entry { path, kind, id });
            }
        }
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(entries)
    }

    /// The bytes an entry contributes to the hash and the export.
    fn content(&self, entry: &Entry) -> Result<Vec<u8>, GitError> {
        match entry.kind {
            Kind::Submodule => Ok(entry.id.as_bytes().to_vec()),
            _ => Ok(self.find(entry.id)?.detach().data),
        }
    }

    fn find(&self, id: ObjectId) -> Result<gix::Object<'_>, GitError> {
        self.inner
            .find_object(id)
            .map_err(|source| GitError::Object {
                id,
                source: Box::new(source),
            })
    }
}

/// The little-endian wire layout of a `fox-tree/1` entry's fixed prefix:
/// the kind byte followed by the 8-byte path length.
#[derive(Endianize, Clone, Copy, Debug, PartialEq, Eq)]
#[endian(le)]
#[repr(C, packed)]
struct EntryHeader {
    kind: u8,
    path_len: u64,
}

/// The little-endian wire layout of the 8-byte length written before a
/// `fox-tree/1` content block.
#[derive(Endianize, Clone, Copy, Debug, PartialEq, Eq)]
#[endian(le)]
#[repr(C)]
struct ContentLength {
    len: u64,
}

/// The width of an [`EntryHeader`] in bytes.
const ENTRY_HEADER_BYTES: usize = size_of::<u8>() + size_of::<u64>();

/// The width of a [`ContentLength`] in bytes.
const CONTENT_LENGTH_BYTES: usize = size_of::<u64>();

const _: () = {
    assert!(size_of::<EntryHeaderWire>() == ENTRY_HEADER_BYTES);
    assert!(offset_of!(EntryHeaderWire, kind) == 0);
    assert!(offset_of!(EntryHeaderWire, path_len) == size_of::<u8>());
    assert!(size_of::<ContentLengthWire>() == CONTENT_LENGTH_BYTES);
    assert!(offset_of!(ContentLengthWire, len) == 0);
};

/// Reads one wire field from its offset in a fixed little-endian record.
#[cfg(test)]
fn read_field<T: FromSlice>(bytes: &[u8], offset: usize) -> T {
    T::read_from_slice(&bytes[offset..]).expect("a wire field fits its fixed-size record")
}

/// Writes one wire field at its offset in a fixed little-endian record.
fn put_field<T: FromSlice>(bytes: &mut [u8], offset: usize, value: T) {
    let mut sink = SliceSink {
        bytes: &mut bytes[offset..],
        written: 0,
    };
    value
        .write_to_extend(&mut sink)
        .expect("a wire field fits its fixed-size record");
    assert_eq!(
        sink.written,
        size_of::<T>(),
        "a wire field writes its whole fixed width"
    );
}

/// Collects a wire field's little-endian bytes into a fixed record.
struct SliceSink<'a> {
    bytes: &'a mut [u8],
    written: usize,
}

impl Extend<u8> for SliceSink<'_> {
    fn extend<T: IntoIterator<Item = u8>>(&mut self, iter: T) {
        for byte in iter {
            self.bytes[self.written] = byte;
            self.written += 1;
        }
    }
}

impl EntryHeader {
    /// The header's little-endian wire bytes.
    fn bytes(self) -> [u8; ENTRY_HEADER_BYTES] {
        let wire = EntryHeaderWire::from(self);
        let mut out = [0; ENTRY_HEADER_BYTES];
        put_field(&mut out, offset_of!(EntryHeaderWire, kind), wire.kind);
        put_field(
            &mut out,
            offset_of!(EntryHeaderWire, path_len),
            wire.path_len,
        );
        out
    }

    /// Reads the header from its little-endian wire bytes.
    #[cfg(test)]
    fn read(bytes: &[u8; ENTRY_HEADER_BYTES]) -> Self {
        Self::from(EntryHeaderWire {
            kind: read_field(bytes, offset_of!(EntryHeaderWire, kind)),
            path_len: read_field(bytes, offset_of!(EntryHeaderWire, path_len)),
        })
    }
}

impl ContentLength {
    /// The length's little-endian wire bytes.
    fn bytes(self) -> [u8; CONTENT_LENGTH_BYTES] {
        let wire = ContentLengthWire::from(self);
        let mut out = [0; CONTENT_LENGTH_BYTES];
        put_field(&mut out, offset_of!(ContentLengthWire, len), wire.len);
        out
    }

    /// Reads a content length from its little-endian wire bytes.
    #[cfg(test)]
    fn read(bytes: &[u8; CONTENT_LENGTH_BYTES]) -> Self {
        Self::from(ContentLengthWire {
            len: read_field(bytes, offset_of!(ContentLengthWire, len)),
        })
    }
}

/// Streams entries into the `fox-tree/1` hash.
struct TreeHasher(blake3::Hasher);

impl TreeHasher {
    fn new() -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(TREE_CONTEXT);
        Self(hasher)
    }

    fn add(&mut self, entry: &Entry, content: &[u8]) {
        let header = EntryHeader {
            kind: entry.kind.tag(),
            path_len: entry.path.len() as u64,
        };
        self.0.update(&header.bytes());
        self.0.update(&entry.path);
        let length = ContentLength {
            len: content.len() as u64,
        };
        self.0.update(&length.bytes());
        self.0.update(content);
    }

    fn finish(self) -> Blake3Digest {
        self.0.finalize().into()
    }
}

fn join(prefix: &BStr, name: &BStr) -> BString {
    let mut path = BString::from(prefix);
    if !path.is_empty() {
        path.push(b'/');
    }
    path.extend_from_slice(name);
    path
}

/// Whether a tree entry name is safe to create as one path component.
fn is_safe_component(name: &BStr) -> bool {
    !(name.is_empty()
        || name == "."
        || name == ".."
        || name.eq_ignore_ascii_case(b".git")
        || name.iter().any(|&b| matches!(b, b'/' | b'\\' | 0)))
}

fn prepare_dest(dest: &Path) -> Result<(), GitError> {
    let export_error = |source| GitError::Export {
        path: dest.to_path_buf(),
        source,
    };
    match fs::read_dir(dest) {
        Ok(mut entries) => {
            if entries.next().is_some() {
                return Err(GitError::ExportNotEmpty {
                    path: dest.to_path_buf(),
                });
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(dest).map_err(export_error)
        }
        Err(error) => Err(export_error(error)),
    }
}

fn write_entry(dest: &Path, entry: &Entry, content: &[u8]) -> Result<(), GitError> {
    let path = dest.join(std::ffi::OsStr::from_bytes(&entry.path));
    let export_error = |source| GitError::Export {
        path: path.clone(),
        source,
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(export_error)?;
    }
    match entry.kind {
        Kind::File | Kind::Executable => {
            fs::write(&path, content).map_err(export_error)?;
            let mode = if entry.kind == Kind::Executable {
                0o755
            } else {
                0o644
            };
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).map_err(export_error)
        }
        Kind::Symlink => symlink(std::ffi::OsStr::from_bytes(content), &path).map_err(export_error),
        Kind::Submodule => fs::create_dir(&path).map_err(export_error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unsafe_components() {
        for bad in ["", ".", "..", ".git", ".GIT", "a/b", "a\\b", "a\0b"] {
            assert!(!is_safe_component(bad.into()), "{bad:?}");
        }
        for good in ["a", ".github", "..a", "git", ".gitignore"] {
            assert!(is_safe_component(good.into()), "{good:?}");
        }
    }

    #[test]
    fn entry_header_has_literal_little_endian_bytes() {
        let header = EntryHeader {
            kind: b'f',
            path_len: 0x0102_0304_0506_0708,
        };
        let fixture = [b'f', 0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01];
        assert_eq!(header.bytes(), fixture);
        assert_eq!(EntryHeader::read(&fixture), header);

        let executable = EntryHeader {
            kind: b'x',
            path_len: 5,
        };
        let fixture = [b'x', 0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
        assert_eq!(executable.bytes(), fixture);
        assert_eq!(EntryHeader::read(&fixture), executable);
    }

    #[test]
    fn content_length_has_literal_little_endian_bytes() {
        let length = ContentLength {
            len: 0x0102_0304_0506_0708,
        };
        let fixture = [0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01];
        assert_eq!(length.bytes(), fixture);
        assert_eq!(ContentLength::read(&fixture), length);

        let small = ContentLength { len: 11 };
        let fixture = [0x0b, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
        assert_eq!(small.bytes(), fixture);
        assert_eq!(ContentLength::read(&fixture), small);
    }

    #[test]
    fn hash_encoding_is_length_prefixed() {
        let entry = |path: &str| Entry {
            path: path.into(),
            kind: Kind::File,
            id: ObjectId::null(gix::hash::Kind::Sha1),
        };
        let mut a = TreeHasher::new();
        a.add(&entry("ab"), b"c");
        let mut b = TreeHasher::new();
        b.add(&entry("a"), b"bc");
        assert_ne!(a.finish(), b.finish());

        // An empty tree hashes to the context alone.
        assert_eq!(TreeHasher::new().finish(), Blake3Digest::of(TREE_CONTEXT));
    }

    #[test]
    fn hash_input_has_literal_little_endian_lengths() {
        let entry = Entry {
            path: "ab".into(),
            kind: Kind::Executable,
            id: ObjectId::null(gix::hash::Kind::Sha1),
        };
        let mut hasher = TreeHasher::new();
        hasher.add(&entry, b"c");

        let mut input = b"fox-tree/1\0".to_vec();
        input.extend_from_slice(&[
            b'x', 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, b'a', b'b', 0x01, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, b'c',
        ]);
        assert_eq!(hasher.finish(), Blake3Digest::of(&input));
    }
}
