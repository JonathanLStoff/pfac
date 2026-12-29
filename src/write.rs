//! Building a bundle from a directory tree.

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use tempfile::NamedTempFile;
use walkdir::WalkDir;
use zip::write::{FileOptions, SimpleFileOptions};
use zip::{AesMode, CompressionMethod, ZipArchive, ZipWriter};

use crate::error::{Error, Result};
use crate::names;

/// How to write a bundle.
///
/// [`create_bundle`] takes the three settings positionally; this is the same
/// thing when there are more of them than reads well as arguments.
#[derive(Clone, Debug)]
pub struct BundleOptions {
    /// Deflate entries rather than storing them.
    ///
    /// **Compressed entries cannot be streamed** — see [`Bundle::stream`] — so
    /// this trades reading an entry in place for a smaller file. For a bundle of
    /// already-compressed media (FLAC, MP4, PNG) it costs time and saves close
    /// to nothing, which is why it is off by default.
    ///
    /// [`Bundle::stream`]: crate::Bundle::stream
    pub compress: bool,

    /// Encrypt entry contents with AES-256.
    ///
    /// **Entry names are not encrypted.** Zip encrypts contents and nothing
    /// else, so the file list, sizes, and timestamps stay readable without the
    /// password. If the names themselves are sensitive, this is not the tool.
    pub password: Option<String>,

    /// Deflate level, 0–9. Ignored when `compress` is false.
    pub level: i64,
}

impl Default for BundleOptions {
    fn default() -> Self {
        BundleOptions {
            compress: false,
            password: None,
            level: 6,
        }
    }
}

impl BundleOptions {
    /// Uncompressed and unencrypted: every entry streamable.
    pub fn stored() -> Self {
        Self::default()
    }

    /// Deflate everything. Entries will not be streamable.
    pub fn compressed() -> Self {
        BundleOptions {
            compress: true,
            ..Self::default()
        }
    }

    /// Encrypt with AES-256 under this password.
    pub fn with_password(mut self, password: impl Into<String>) -> Self {
        self.password = Some(password.into());
        self
    }

    /// The zip-level options these settings describe.
    ///
    /// The lifetime is not decoration: `with_aes_encryption` *borrows* the
    /// password, so the options cannot outlive the `BundleOptions` they came
    /// from. `SimpleFileOptions` is `FileOptions<'static, ()>`, which is exactly
    /// what a borrowed password cannot satisfy.
    fn file_options(&self) -> FileOptions<'_, 'static, ()> {
        let method = if self.compress {
            CompressionMethod::Deflated
        } else {
            CompressionMethod::Stored
        };

        let options = SimpleFileOptions::default()
            .compression_method(method)
            // uid/gid and the writing machine's umask describe that machine, not
            // the bundle. Normalised so a round trip does not carry them.
            .unix_permissions(0o644)
            .large_file(false);

        let options = if self.compress {
            options.compression_level(Some(self.level))
        } else {
            options
        };

        match self.password.as_deref() {
            // AES-256 only. Never ZipCrypto: zip's legacy scheme is broken, and
            // writing it would be offering a guarantee that does not hold.
            Some(password) => options.with_aes_encryption(AesMode::Aes256, password),
            None => options,
        }
    }
}

/// The extension this crate suggests, without requiring it.
///
/// A convention and nothing more — see [`create_bundle`] on why no code here
/// looks at it.
pub const DEFAULT_EXTENSION: &str = "pfac";

/// Adds [`DEFAULT_EXTENSION`] to a path that has no extension at all.
///
/// A convenience for a caller who wants the convention applied — `create_bundle`
/// itself writes exactly the path it is given, since silently saving to a
/// different filename than the one asked for would be the worse surprise.
///
/// A path that already has an extension is returned untouched, whatever that
/// extension is.
///
/// ```
/// use std::path::Path;
/// use pfac::with_default_extension;
///
/// assert_eq!(with_default_extension("assets"), Path::new("assets.pfac"));
///
/// // Anything already extended is left alone.
/// assert_eq!(with_default_extension("assets.zip"), Path::new("assets.zip"));
/// assert_eq!(with_default_extension("v1.2/assets.bundle"), Path::new("v1.2/assets.bundle"));
/// ```
pub fn with_default_extension(path: impl Into<PathBuf>) -> PathBuf {
    let path = path.into();

    match path.extension() {
        Some(_) => path,
        None => path.with_extension(DEFAULT_EXTENSION),
    }
}

/// Bundles `input_dir` into a zip at `output_file`.
///
/// Subfolders come along at any depth, named `/`-separated relative to
/// `input_dir` — `textures/wood/diffuse.png`, whatever the platform. Empty
/// directories are kept.
///
/// Files are streamed in with [`io::copy`], so bundling a 4 GB video does not
/// need 4 GB of memory.
///
/// The bundle is built beside `output_file` and renamed into place, so an
/// interrupted run leaves any previous bundle exactly as it was rather than a
/// truncated file where it used to be.
///
/// # The extension is yours
///
/// `output_file` is written exactly as given. Nothing in this crate inspects a
/// file's name: [`Bundle::open`](crate::Bundle::open) identifies a bundle by
/// reading zip's own central directory, so `.pfac`, `.zip`, `.bundle`,
/// `.myapp-project`, or no extension at all are all equally valid, and renaming
/// one afterwards does not stop it opening.
///
/// [`DEFAULT_EXTENSION`] is `pfac` as a convention, and
/// [`with_default_extension`] applies it for callers who want it.
///
/// ```no_run
/// // Uncompressed, so every entry can be streamed back out.
/// pfac::create_bundle("./assets".as_ref(), "assets.pfac".as_ref(), false, None)?;
///
/// // Any other extension does the same thing.
/// pfac::create_bundle("./assets".as_ref(), "assets.zip".as_ref(), false, None)?;
/// pfac::create_bundle("./assets".as_ref(), "level-01.myapp".as_ref(), false, None)?;
///
/// // Compressed and encrypted. Entries will need `read`, not `stream`.
/// pfac::create_bundle("./docs".as_ref(), "docs.pfac".as_ref(), true, Some("hunter2"))?;
/// # Ok::<(), pfac::Error>(())
/// ```
///
/// # Errors
///
/// [`Error::BadName`] if a file's path cannot be represented portably,
/// [`Error::Io`] for filesystem trouble, [`Error::Zip`] if the archive cannot be
/// written.
pub fn create_bundle(
    input_dir: &Path,
    output_file: &Path,
    compress: bool,
    password: Option<&str>,
) -> Result<()> {
    let options = BundleOptions {
        compress,
        password: password.map(str::to_string),
        ..Default::default()
    };

    create_bundle_with(input_dir, output_file, &options)
}

/// [`create_bundle`], with the settings as a struct.
pub fn create_bundle_with(
    input_dir: &Path,
    output_file: &Path,
    options: &BundleOptions,
) -> Result<()> {
    let mut bundle = BundleWriter::create(output_file, options)?;
    let base = options.file_options();

    for entry in WalkDir::new(input_dir)
        .follow_links(false)
        .sort_by_file_name()
    {
        let entry = entry.map_err(|error| {
            let path = error.path().unwrap_or(input_dir).to_path_buf();
            Error::io(
                path,
                error
                    .into_io_error()
                    .unwrap_or_else(|| io::Error::other("could not walk the input directory")),
            )
        })?;

        let relative = match entry.path().strip_prefix(input_dir) {
            Ok(relative) if !relative.as_os_str().is_empty() => relative,
            // The root itself, which needs no entry.
            _ => continue,
        };

        let name = names::normalize(&relative.to_string_lossy())?;

        // Not followed and not stored: a link is a reference to this
        // machine, and a bundle is meant to travel.
        if entry.path_is_symlink() {
            continue;
        }

        if entry.file_type().is_dir() {
            // Kept so an empty directory survives the round trip; walkdir
            // plus `is_file()` alone would drop it.
            bundle
                .zip
                .add_directory(&name, base)
                .map_err(|error| Error::zip(output_file, &name, error))?;
            continue;
        }

        if !entry.file_type().is_file() {
            // Sockets, fifos, devices. A bundle is files and directories.
            continue;
        }

        if names::part_of(&name).is_some() {
            return Err(Error::bad_name(name, "is named like a part of a split entry"));
        }

        let source = File::open(entry.path()).map_err(|error| Error::io(entry.path(), error))?;
        let length = source.metadata().map_err(|error| Error::io(entry.path(), error))?.len();
        bundle.land(&name, &mut BufReader::with_capacity(64 * 1024, source), length, entry.path())?;
    }

    bundle.finish()
}

/// A bundle being built entry by entry, for content that is produced rather
/// than already sitting in a directory.
///
/// [`create_bundle`] needs the files to exist first. An exporter — a FLAC
/// encoder, a video muxer — wants the opposite: somewhere to *write* that ends
/// up in the bundle. [`entry`](BundleWriter::entry) is that somewhere: an
/// [`EntryWriter`] that is [`Write`] + [`Seek`] + [`Read`], so it goes anywhere
/// an exporter would otherwise take a file.
///
/// ```no_run
/// use std::io::Write;
/// use pfac::{BundleOptions, BundleWriter};
///
/// let mut bundle = BundleWriter::create("take.pfac", &BundleOptions::stored())?;
///
/// let mut entry = bundle.entry("music/take.flac")?;
/// entry.write_all(b"fLaC")?;      // an encoder writes here instead of to a path
/// entry.finish()?;                // only now is it in the bundle
///
/// bundle.finish()?;               // only now is the bundle on disk
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// Like [`create_bundle`], the bundle is built beside `output_file` and renamed
/// into place by [`finish`](BundleWriter::finish); dropping the writer without
/// finishing leaves any previous bundle as it was and writes nothing.
pub struct BundleWriter {
    zip: ZipWriter<Target>,
    output: PathBuf,
    options: BundleOptions,
    /// Names already in the bundle, so a repeat fails when it is opened rather
    /// than after a four-gigabyte export has been spooled.
    written: HashSet<String>,
    /// The bundle being updated, whose other entries are carried over at
    /// [`finish`](BundleWriter::finish).
    source: Option<PathBuf>,
    /// Entries of `source` that are not carried over.
    removed: HashSet<String>,
    /// Appending: the journal, locked for as long as the append runs, so [`recover`] (a reader
    /// opening the bundle meanwhile) leaves it alone; and this process's one-append-at-a-time turn.
    journal: Option<Journal>,
    _turn: Option<Turn>,
    part_size: u64,
    failed: bool,
}

/// One append at a time in this process: two would each write after the same last entry. A flag
/// and a condvar rather than a held `MutexGuard`, so the writer stays `Send`.
static APPENDING: (std::sync::Mutex<bool>, std::sync::Condvar) = (std::sync::Mutex::new(false), std::sync::Condvar::new());

/// This process's turn to append, given back when dropped.
struct Turn;

impl Turn {
    fn take() -> Self {
        let (busy, freed) = &APPENDING;
        let mut busy = busy.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        while *busy {
            busy = freed.wait(busy).unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        *busy = true;
        Turn
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        let (busy, freed) = &APPENDING;
        *busy.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = false;
        freed.notify_one();
    }
}

/// Where a [`BundleWriter`] writes: a new bundle beside the old one, renamed
/// over it at the end, or (appending) the bundle itself.
enum Target {
    Temp(NamedTempFile),
    InPlace(File),
}

impl Read for Target {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Target::Temp(file) => file.read(buf),
            Target::InPlace(file) => file.read(buf),
        }
    }
}

impl Write for Target {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Target::Temp(file) => file.write(buf),
            Target::InPlace(file) => file.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Target::Temp(file) => file.flush(),
            Target::InPlace(file) => file.flush(),
        }
    }
}

impl Seek for Target {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        match self {
            Target::Temp(file) => file.seek(pos),
            Target::InPlace(file) => file.seek(pos),
        }
    }
}

/// The journal an append keeps beside `bundle` until it is done: what to put
/// back if it is not.
fn journal_path(bundle: &Path) -> PathBuf {
    let mut name = bundle.as_os_str().to_owned();
    name.push(".journal");
    PathBuf::from(name)
}

/// Undoes an [`append`](BundleWriter::append) that never finished (a crash, a
/// power cut): the bundle's old index goes back where it was and what was
/// appended after it is cut off, so the bundle reads exactly as it did before.
/// Returns whether there was one to undo. [`Bundle::open`](crate::Bundle::open)
/// and `append` call it first.
///
/// # Errors
///
/// [`Error::Io`] if the journal or the bundle cannot be read or written.
pub fn recover(bundle: impl AsRef<Path>) -> Result<bool> {
    undo(bundle.as_ref(), false)
}

/// `turn`: the caller holds this process's [`Turn`].
fn undo(bundle: &Path, turn: bool) -> Result<bool> {
    let journal = journal_path(bundle);
    let mut record = match std::fs::OpenOptions::new().read(true).write(true).open(&journal) {
        Ok(record) => record,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        // In use (being deleted by an append finishing, say): not one to undo.
        Err(_) => return Ok(false),
    };
    // Locked: an append is running now, not one cut short. Leave it be.
    // With the turn, the only one who can hold it is a reader undoing the append before.
    if turn {
        record.lock().map_err(|error| Error::io(&journal, error))?;
    } else if record.try_lock().is_err() {
        return Ok(false);
    }
    let mut saved = Vec::new();
    record.read_to_end(&mut saved).map_err(|error| Error::io(&journal, error))?;
    // Journal: the bundle's length, where its index started, then the index's bytes.
    // Too short: the journal was cut off before the append began, is being written now, or was
    // blanked by an append that finished. The bundle is whole; only the next append clears it away.
    if saved.len() < 16 && !turn {
        return Ok(false);
    }
    if saved.len() >= 16 {
        let length = u64::from_le_bytes(saved[..8].try_into().expect("eight bytes"));
        let start = u64::from_le_bytes(saved[8..16].try_into().expect("eight bytes"));
        let tail = &saved[16..];
        if start.checked_add(tail.len() as u64) == Some(length) {
            let io = |error| Error::io(bundle, error);
            let mut file = std::fs::OpenOptions::new().write(true).open(bundle).map_err(io)?;
            file.seek(SeekFrom::Start(start)).map_err(io)?;
            file.write_all(tail).map_err(io)?;
            file.set_len(length).map_err(io)?;
            file.sync_all().map_err(io)?;
        }
    }
    let undone = saved.len() >= 16;
    let removed = retire(&record, &journal);
    drop(record);
    removed.map(|()| undone)
}

/// A running append's journal. Dropped with its record still in it, the append was abandoned and
/// is undone at once: left behind, the journal would be played back over whatever replaced the
/// bundle since.
struct Journal {
    record: Option<File>,
    bundle: PathBuf,
}

impl Drop for Journal {
    fn drop(&mut self) {
        if let Some(record) = self.record.take() {
            // Unlocked first: `undo` opens it again.
            drop(record);
            let _ = undo(&self.bundle, true);
        }
    }
}

/// Blanks `record`, then removes it, while it is still locked: whoever opened it before it went
/// and gets the lock after finds nothing to undo.
fn retire(record: &File, journal: &Path) -> Result<()> {
    record.set_len(0).map_err(|error| Error::io(journal, error))?;
    match std::fs::remove_file(journal) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(Error::io(journal, error)),
        _ => Ok(()),
    }
}

impl BundleWriter {
    /// Adds entries to the existing bundle at `bundle` in place: they are
    /// written after its last entry, and a new index after them. Nothing
    /// already in the bundle is copied, so adding to a large bundle costs only
    /// what is added — where [`update`](BundleWriter::update) rewrites it all.
    ///
    /// Crash-safe through a journal beside the bundle (`<bundle>.journal`)
    /// holding its old index: an append that does not
    /// [`finish`](BundleWriter::finish) — dropped, or cut short by a crash — is
    /// undone, the bundle reading as it did before, by [`recover`], which the
    /// next `append` or [`Bundle::open`](crate::Bundle::open) runs.
    ///
    /// Only adds: a name already in the bundle is refused (use `update` to
    /// replace or [`remove`](BundleWriter::remove) one). `options` apply to the
    /// entries written here, as for `update`.
    ///
    /// # Errors
    ///
    /// [`Error::Io`] if the bundle or its journal cannot be read or written,
    /// [`Error::Zip`] if it is not a bundle.
    pub fn append(bundle: impl AsRef<Path>, options: &BundleOptions) -> Result<Self> {
        let bundle = bundle.as_ref();
        let turn = Turn::take();
        undo(bundle, true)?;
        let io = |error| Error::io(bundle, error);

        let mut file = std::fs::OpenOptions::new().read(true).write(true).open(bundle).map_err(io)?;
        let length = file.metadata().map_err(io)?.len();
        let (start, names) = {
            let mut archive = ZipArchive::new(BufReader::new(&mut file)).map_err(|error| Error::zip(bundle, "", error))?;
            let mut start = length;
            for index in 0..archive.len() {
                if let Ok(entry) = archive.by_index_raw(index) {
                    start = start.min(entry.central_header_start());
                }
            }
            // An empty bundle: its index is the end record alone, the last 22 bytes and any comment.
            if archive.is_empty() {
                start = length.saturating_sub(22 + archive.comment().len() as u64);
            }
            let mut names = archive.file_names().map(|name| name.map(|name| name.trim_end_matches('/').to_string())).collect::<std::result::Result<HashSet<_>, _>>().map_err(|error| Error::zip(bundle, "", error))?;
            let whole: Vec<String> = names.iter().filter_map(|name| names::part_of(name).map(|(base, _, _)| base.to_string())).collect();
            names.extend(whole);
            (start, names)
        };

        // The journal first, on disk, before a byte of the bundle changes.
        let mut tail = Vec::with_capacity((length - start) as usize);
        file.seek(SeekFrom::Start(start)).map_err(io)?;
        (&mut file).take(length - start).read_to_end(&mut tail).map_err(io)?;
        let journal = journal_path(bundle);
        let mut saved = Vec::with_capacity(16 + tail.len());
        saved.extend_from_slice(&length.to_le_bytes());
        saved.extend_from_slice(&start.to_le_bytes());
        saved.extend_from_slice(&tail);
        // A new file, or another process is appending to this bundle now.
        let mut record = std::fs::OpenOptions::new().write(true).create_new(true).open(&journal).map_err(|error| Error::io(&journal, error))?;
        record.lock().map_err(|error| Error::io(&journal, error))?;
        record.write_all(&saved).map_err(|error| Error::io(&journal, error))?;
        record.sync_all().map_err(|error| Error::io(&journal, error))?;

        file.seek(SeekFrom::Start(0)).map_err(io)?;
        let zip = ZipWriter::new_append(Target::InPlace(file)).map_err(|error| Error::zip(bundle, "", error))?;
        Ok(BundleWriter {
            zip,
            output: bundle.to_path_buf(),
            options: options.clone(),
            // Its entries count as written: a repeat is refused when opened.
            written: names,
            source: None,
            removed: HashSet::new(),
            journal: Some(Journal { record: Some(record), bundle: bundle.to_path_buf() }),
            _turn: Some(turn),
            part_size: names::PART_SIZE,
            failed: false,
        })
    }

    /// Starts a bundle at `output_file`, which is not touched until
    /// [`finish`](BundleWriter::finish).
    ///
    /// # Errors
    ///
    /// [`Error::Io`] if the directory cannot be made or written to.
    pub fn create(output_file: impl AsRef<Path>, options: &BundleOptions) -> Result<Self> {
        Self::start(output_file.as_ref(), options, None)
    }

    /// Starts an update of the existing bundle at `bundle`: entries written
    /// here are added to it, or replace the entries of the same name, and every
    /// other entry is carried over untouched.
    ///
    /// Carried over means copied as stored — compressed and encrypted entries
    /// are not decompressed, decrypted, or recompressed, so the work is a copy
    /// of the file and no more. It is still a rewrite: the bundle is built
    /// beside the original and renamed over it by
    /// [`finish`](BundleWriter::finish), so an interrupted update leaves the
    /// original exactly as it was.
    ///
    /// `options` apply to the entries written *here*. Use the password the
    /// bundle already has, or the bundle ends up with entries under two.
    ///
    /// ```no_run
    /// use std::io::Write;
    /// use pfac::{BundleOptions, BundleWriter};
    ///
    /// let mut bundle = BundleWriter::update("project.pfac", &BundleOptions::stored())?;
    /// let mut entry = bundle.entry("core.planet")?;   // replaces the old one
    /// entry.write_all(b"new contents")?;
    /// entry.finish()?;
    /// bundle.finish()?;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    ///
    /// # Errors
    ///
    /// [`Error::Io`] if `bundle` cannot be read; the bundle itself is read at
    /// [`finish`](BundleWriter::finish), where [`Error::Zip`] reports one that
    /// is not a bundle.
    pub fn update(bundle: impl AsRef<Path>, options: &BundleOptions) -> Result<Self> {
        let bundle = bundle.as_ref();

        // Failing here, not after an export has been spooled.
        File::open(bundle).map_err(|error| Error::io(bundle, error))?;

        Self::start(bundle, options, Some(bundle.to_path_buf()))
    }

    fn start(output_file: &Path, options: &BundleOptions, source: Option<PathBuf>) -> Result<Self> {

        // The temporary has to share a filesystem with the destination, or the
        // rename becomes a copy and a copy is not atomic.
        let temp = match output_file.parent().filter(|p| !p.as_os_str().is_empty()) {
            Some(dir) => {
                std::fs::create_dir_all(dir).map_err(|error| Error::io(dir, error))?;
                NamedTempFile::new_in(dir).map_err(|error| Error::io(dir, error))?
            }
            None => NamedTempFile::new().map_err(|error| Error::io(output_file, error))?,
        };

        Ok(BundleWriter {
            zip: ZipWriter::new(Target::Temp(temp)),
            output: output_file.to_path_buf(),
            options: options.clone(),
            written: HashSet::new(),
            source,
            removed: HashSet::new(),
            journal: None,
            _turn: None,
            part_size: names::PART_SIZE,
            failed: false,
        })
    }

    /// Sets the size above which an entry is split into several part entries, each at most this
    /// large. The default is 2 GiB; a zip entry cannot pass 4 GiB. [`Bundle`](crate::Bundle)
    /// reads a split entry back as one.
    pub fn set_part_size(&mut self, bytes: u64) {
        self.part_size = bytes.clamp(1, names::PART_SIZE);
    }

    fn land(&mut self, name: &str, source: &mut dyn Read, length: u64, origin: &Path) -> Result<()> {
        let landed = self.land_parts(name, source, length, origin);
        self.failed |= landed.is_err();
        landed
    }

    fn land_parts(&mut self, name: &str, source: &mut dyn Read, length: u64, origin: &Path) -> Result<()> {
        if length <= self.part_size {
            return self.land_one(name, source, u64::MAX, origin).map(|_| ());
        }
        let count = length.div_ceil(self.part_size);
        if count > names::MAX_PARTS {
            return Err(Error::bad_name(name, "is too large to split into parts"));
        }
        let mut left = length;
        for number in 1..=count {
            let take = left.min(self.part_size);
            let copied = self.land_one(&names::part_name(name, number as u32, count as u32), source, take, origin)?;
            if copied != take {
                return Err(Error::io(origin, io::Error::new(io::ErrorKind::UnexpectedEof, "the source ended before its length")));
            }
            left -= take;
        }
        Ok(())
    }

    fn land_one(&mut self, name: &str, source: &mut dyn Read, limit: u64, origin: &Path) -> Result<u64> {
        self.zip
            .start_file(name, self.options.file_options())
            .map_err(|error| Error::zip(&self.output, name, error))?;
        io::copy(&mut source.take(limit), &mut self.zip).map_err(|error| Error::io(origin, error))
    }

    /// Opens a new entry called `name` to be written.
    ///
    /// The name is normalised as [`create_bundle`] normalises one, so
    /// `music\take.flac` is stored as `music/take.flac`.
    ///
    /// Only one entry is open at a time — the borrow sees to that — and each
    /// must be [`finish`](EntryWriter::finish)ed to land in the bundle.
    ///
    /// # Errors
    ///
    /// [`Error::BadName`] for a name that cannot be stored portably, or one
    /// already in this bundle; [`Error::Io`] if the scratch file cannot be made.
    pub fn entry(&mut self, name: &str) -> Result<EntryWriter<'_>> {
        let name = names::normalize(name)?;

        if self.written.contains(&name) {
            return Err(Error::bad_name(name, "already written to this bundle"));
        }

        if names::part_of(&name).is_some() {
            return Err(Error::bad_name(name, "is named like a part of a split entry"));
        }

        // Anonymous: no name on disk, gone when it closes, so a crash leaves
        // nothing behind to clean up.
        let spool = tempfile::tempfile().map_err(|error| Error::io(&self.output, error))?;

        Ok(EntryWriter {
            bundle: self,
            name,
            spool,
        })
    }

    /// Leaves `name` out of the bundle when it is finished, for a bundle being
    /// [`update`](BundleWriter::update)d. Returns whether the bundle had it.
    ///
    /// A name that is not there is not an error: removing something already gone
    /// is the same end state, and the answer is in the return value for a caller
    /// that cares. Nothing happens to the bundle on disk until
    /// [`finish`](BundleWriter::finish), so dropping the writer undoes it.
    ///
    /// ```no_run
    /// use pfac::{BundleOptions, BundleWriter};
    ///
    /// let mut bundle = BundleWriter::update("project.pfac", &BundleOptions::stored())?;
    /// if !bundle.remove("asset/audio/old.flac")? {
    ///     println!("it was already gone");
    /// }
    /// bundle.finish()?;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    ///
    /// # Errors
    ///
    /// [`Error::BadName`] for a name that cannot be stored portably, or one
    /// already written to this bundle (that entry is in the new bundle and
    /// cannot be taken back out); [`Error::Zip`] if the bundle cannot be read.
    pub fn remove(&mut self, name: &str) -> Result<bool> {
        let name = names::normalize(name)?;

        if self.written.contains(&name) {
            return Err(Error::bad_name(name, "already written to this bundle"));
        }

        let existed = match &self.source {
            Some(source) => {
                let file = File::open(source).map_err(|error| Error::io(source, error))?;
                let archive = ZipArchive::new(BufReader::new(file))
                    .map_err(|error| Error::zip(source, "", error))?;
                // A directory is stored as `name/`.
                archive.file_names().any(|stored| stored.is_ok_and(|stored| stored.trim_end_matches('/') == name || names::logical(&stored) == name))
            }
            None => false,
        };

        self.removed.insert(name);

        Ok(existed)
    }

    /// Writes the index, flushes, and renames the bundle into place.
    ///
    /// # Errors
    ///
    /// [`Error::Zip`] if the archive cannot be finished, [`Error::Io`] if it
    /// cannot be flushed or moved.
    pub fn finish(mut self) -> Result<()> {
        if self.failed {
            return Err(Error::io(&self.output, io::Error::other("an entry failed while it was being written")));
        }
        let _turn = self.source.is_some().then(Turn::take);
        // An append a crash cut short: undone now, or its journal would outlive the bundle it is for.
        if let Some(source) = &self.source {
            undo(source, true)?;
        }
        if let Some(source) = &self.source {
            let file = File::open(source).map_err(|error| Error::io(source, error))?;
            let mut archive = ZipArchive::new(BufReader::new(file))
                .map_err(|error| Error::zip(source, "", error))?;

            for index in 0..archive.len() {
                let entry = archive
                    .by_index_raw(index)
                    .map_err(|error| Error::zip(source, "", error))?;

                // A directory is `name/`; an entry written here has no slash.
                let full = entry.name().map_err(|error| Error::zip(source, "", error))?.into_owned();
                let stored = full.trim_end_matches('/');
                let whole = names::logical(&full);
                if [stored, whole].iter().any(|name| self.written.contains(*name) || self.removed.contains(*name)) {
                    continue;
                }

                let name = full.clone();
                self.zip
                    .raw_copy_file(entry)
                    .map_err(|error| Error::zip(&self.output, &name, error))?;
            }
        }

        let output_file = self.output;
        let target = self
            .zip
            .finish()
            .map_err(|error| Error::zip(&output_file, "", error))?;

        // Both buffers: the file's, then the kernel's. Skipping either means the
        // rename can publish a bundle whose tail is not on disk yet — or, in
        // place, the journal can go while the new index is not on disk.
        match target {
            Target::Temp(mut temp) => {
                temp.flush().map_err(|error| Error::io(&output_file, error))?;
                temp.as_file().sync_all().map_err(|error| Error::io(&output_file, error))?;
                publish(temp, &output_file)
            }
            Target::InPlace(mut file) => {
                file.flush().map_err(|error| Error::io(&output_file, error))?;
                file.sync_all().map_err(|error| Error::io(&output_file, error))?;
                // Removed while still locked and open: a reader opening the bundle in between
                // must never find it unlocked and undo this append.
                let journal = journal_path(&output_file);
                self.journal.take().and_then(|mut kept| kept.record.take()).map_or(Ok(()), |record| retire(&record, &journal))
            }
        }
    }
}

/// Renames the finished `temp` over `output_file`.
///
/// `std::fs::rename`, not [`NamedTempFile::persist`]: on Windows `persist` is
/// `MoveFileExW`, which refuses (os error 5, access denied) to replace a file
/// that anything has open — and a bundle being updated is often open, by the
/// readers streaming its entries. `std::fs::rename` uses POSIX semantics where
/// Windows has them, as every other platform does: the bundle is replaced, and
/// a reader that already had it open goes on reading the old one.
fn publish(temp: NamedTempFile, output_file: &Path) -> Result<()> {
    // `keep` closes the file and takes it out of tempfile's hands, so it is not
    // deleted on drop, and on Windows clears the temporary attribute it was
    // made with — or the published bundle would keep it.
    let temp = temp
        .into_temp_path()
        .keep()
        .map_err(|error| Error::io(output_file, error.error))?;

    if let Err(error) = std::fs::rename(&temp, output_file) {
        // Ours to clean up now that tempfile has let it go.
        let _ = std::fs::remove_file(&temp);
        return Err(Error::io(output_file, error));
    }

    Ok(())
}

/// One entry of a [`BundleWriter`], written to as a file would be.
///
/// [`Write`] + [`Seek`] + [`Read`], so it fits exporters that patch a header
/// after the fact (FLAC's total length) or move an index to the front (MP4's
/// `moov`). A zip entry cannot do either — it is written once, forward — so the
/// bytes are held in an anonymous scratch file, and copied into the bundle by
/// [`finish`](EntryWriter::finish). The scratch file is disk, not memory: an
/// export of any size costs a copy, never a buffer the size of the export.
///
/// Unbuffered: wrap it in a [`BufWriter`](std::io::BufWriter) when writing in
/// small pieces.
///
/// **An entry that is dropped, not finished, is discarded** — nothing reaches
/// the bundle. That is deliberate: an export that failed halfway should not
/// leave half a file in there. Dropping cannot report an error, so landing the
/// entry is an explicit call.
pub struct EntryWriter<'a> {
    bundle: &'a mut BundleWriter,
    name: String,
    spool: File,
}

impl EntryWriter<'_> {
    /// The name the entry will have, as normalised.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Copies what was written into the bundle, and returns how many bytes that
    /// was.
    ///
    /// # Errors
    ///
    /// [`Error::Zip`] if the entry cannot be added, [`Error::Io`] if the scratch
    /// file cannot be read back.
    pub fn finish(mut self) -> Result<u64> {
        let output = self.bundle.output.clone();
        let io = |error| Error::io(&output, error);

        let length = self.spool.metadata().map_err(io)?.len();
        self.spool.seek(SeekFrom::Start(0)).map_err(io)?;

        let bundle = self.bundle;
        bundle.land(&self.name, &mut BufReader::with_capacity(64 * 1024, &mut self.spool), length, &output)?;

        bundle.written.insert(self.name);

        Ok(length)
    }
}

impl Write for EntryWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.spool.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.spool.flush()
    }
}

impl Read for EntryWriter<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.spool.read(buf)
    }
}

impl Seek for EntryWriter<'_> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.spool.seek(pos)
    }
}

// A writer goes to whichever thread does the work (an encoder's).
const _: fn() = || {
    fn send<T: Send>() {}
    send::<BundleWriter>();
};
