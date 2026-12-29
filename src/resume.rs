//! Pin validated handles for the whole transfer. The standard filesystem
//! backend's overwrite mode would create missing paths and resize files.
mod journal;

use anyhow::{Context, Result, bail, ensure};
use cap_std::{
    ambient_authority,
    fs::{Dir, OpenOptions},
};
use fs2::FileExt;
use indicatif::BinaryBytes;
use journal::Journal;
use librqbit::{
    ByteBufOwned, ManagedTorrentShared, TorrentMetadata, ValidatedTorrentMetaV1Info,
    storage::{
        BoxStorageFactory, StorageFactory, StorageFactoryExt, TorrentStorage,
        filesystem::OurFileExt,
    },
};
use sha1::{Digest, Sha1};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, IoSlice},
    path::{Path, PathBuf},
    sync::Arc,
};

use tokio_util::sync::CancellationToken;

type Info = ValidatedTorrentMetaV1Info<ByteBufOwned>;

// Keep all names in the payload available, even on case-insensitive volumes.
fn marker_name(info: &Info) -> PathBuf {
    let names: HashSet<_> = info
        .iter_file_details()
        .filter_map(|entry| {
            entry
                .filename
                .iter_components()
                .next()
                .map(|s| s.to_ascii_lowercase())
        })
        .collect();
    let mut name = String::from(".ezt-resume");
    for n in 1.. {
        if !names.contains(&name) {
            break;
        }
        name = format!(".ezt-resume-{n}");
    }
    name.into()
}

#[cfg(unix)]
fn identity(file: &File) -> Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.nlink() == 1,
        "expected a regular file without hard links"
    );
    Ok((meta.dev(), meta.ino()))
}

#[cfg(windows)]
fn identity(file: &File) -> Result<(u64, u64)> {
    let meta = winapi_util::file::information(file)?;
    ensure!(
        file.metadata()?.is_file()
            && meta.number_of_links() == 1
            && meta.file_attributes() & 0x400 == 0,
        "expected a regular file without links"
    );
    Ok((meta.volume_serial_number(), meta.file_index()))
}

fn open_file(root: &Dir, path: &Path, resume: bool) -> Result<File> {
    let parent = path.parent().context("empty file path")?;
    if !resume && !parent.as_os_str().is_empty() {
        root.create_dir_all(parent)?;
    }
    for dir in parent.ancestors().filter(|p| !p.as_os_str().is_empty()) {
        ensure!(
            root.symlink_metadata(dir)?.is_dir(),
            "expected a directory without links at {dir:?}"
        );
    }
    if resume {
        ensure!(
            root.symlink_metadata(path)?.is_file(),
            "expected a regular file at {path:?}"
        );
    }
    Ok(root
        .open_with(
            path,
            OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(!resume),
        )?
        .into_std())
}

// Extending a new file leaves holes on sparse Unix filesystems. Windows
// requires opting in before setting the length. Volumes without sparse
// support can still store the download as ordinary files.
fn size_new_file(file: &File, len: u64) -> io::Result<()> {
    #[cfg(windows)]
    if len > 0 {
        use std::{os::windows::io::AsRawHandle, ptr};
        use windows_sys::Win32::System::{IO::DeviceIoControl, Ioctl::FSCTL_SET_SPARSE};
        let mut returned = 0;
        // SAFETY: the file and byte count outlive the synchronous call.
        // FSCTL_SET_SPARSE with no input sets the sparse attribute.
        unsafe {
            DeviceIoControl(
                file.as_raw_handle(),
                FSCTL_SET_SPARSE,
                ptr::null(),
                0,
                ptr::null_mut(),
                0,
                &mut returned,
                ptr::null_mut(),
            );
        }
    }
    file.set_len(len)
}

fn check_space(needed: u64, available: u64) -> Result<()> {
    ensure!(
        needed <= available,
        "insufficient disk space: need {}, available {}",
        BinaryBytes(needed),
        BinaryBytes(available)
    );
    Ok(())
}

#[derive(Clone)]
pub struct Destination(Arc<Partial>);

struct Partial {
    dest: PathBuf,
    info: Info,
    files: Vec<Option<File>>,
    offsets: Vec<u64>,
    journal: Journal,
    marker_path: PathBuf,
    cancel: CancellationToken,
}

impl Destination {
    pub fn open(
        dest: PathBuf,
        info: Info,
        hash: &[u8; 20],
        resume: bool,
        cancel: CancellationToken,
    ) -> Result<Self> {
        let parent = dest.parent().context("missing parent")?;
        let size = Journal::size(&info);
        if !resume {
            fs::create_dir_all(parent)?;
            check_space(
                info.iter_file_details()
                    .filter(|f| !f.attrs().padding)
                    .fold(size, |total, file| total.saturating_add(file.len)),
                fs2::available_space(parent)?,
            )?;
            fs::create_dir(&dest).with_context(|| format!(
                "cannot create {dest:?}; choose an unused destination with -o or use --resume for an interrupted download"
            ))?;
        }
        ensure!(
            dest.symlink_metadata()?.is_dir(),
            "expected a download directory without links"
        );
        let root = Dir::open_ambient_dir(&dest, ambient_authority())?;
        let marker_path = marker_name(&info);
        let marker =
            open_file(&root, &marker_path, resume).context("cannot open ezt resume record")?;
        marker.try_lock().context("download already in use")?;
        let mut files = Vec::new();
        let mut offsets = Vec::new();
        let mut needed = if resume {
            size.saturating_sub(marker.allocated_size()?)
        } else {
            0
        };
        for entry in info.iter_file_details_ext() {
            // Complete a fresh journal before stopping so the folder can be resumed.
            if resume {
                ensure!(!cancel.is_cancelled(), "download cancelled");
            }
            offsets.push(entry.offset);
            if entry.details.attrs().padding {
                files.push(None);
                continue;
            }
            let path = entry.details.filename.to_pathbuf();
            let f = open_file(&root, &path, resume).with_context(|| format!("opening {path:?}"))?;
            if resume {
                ensure!(
                    f.metadata()?.len() == entry.details.len,
                    "length changed for {path:?}"
                );
                needed =
                    needed.saturating_add(entry.details.len.saturating_sub(f.allocated_size()?));
            } else {
                size_new_file(&f, entry.details.len)?;
            }
            files.push(Some(f));
        }
        let journal = Journal::open(marker, &info, hash, &files, resume)?;
        let result = Self(Arc::new(Partial {
            dest,
            info,
            files,
            offsets,
            journal,
            marker_path,
            cancel,
        }));
        if resume {
            check_space(needed, fs2::available_space(&result.0.dest)?)?;
            result.check(false)?;
        }
        Ok(result)
    }

    // Dropping a spawn_blocking future leaves it running. session.stop()
    // cancels this token so a long disk scan can release the journal promptly.
    fn check_running(&self) -> Result<()> {
        ensure!(!self.0.cancel.is_cancelled(), "download cancelled");
        Ok(())
    }

    fn file(&self, id: usize) -> Result<&File> {
        self.0
            .files
            .get(id)
            .and_then(Option::as_ref)
            .context("unknown file")
    }

    // Initial checks distinguish edits from interrupted writes. The final
    // pass independently hashes the actual files, including cross-file pieces.
    fn check(&self, final_pass: bool) -> Result<()> {
        let p = &self.0;
        let bar = crate::source::progress(
            if final_pass { "Verifying" } else { "Checking" },
            p.info.lengths().total_length(),
        );
        let mut buf = vec![0; 64 * 1024];
        let mut hash = Sha1::new();
        let mut piece = 0;
        for (id, entry) in p.info.iter_file_details_ext().enumerate() {
            let mut pos = entry.offset;
            let limit = pos + entry.details.len;
            while pos < limit {
                self.check_running()?;
                let len = p.journal.block_remaining(pos).min(limit - pos) as usize;
                let data = &mut buf[..len];
                if let Some(file) = &p.files[id] {
                    file.pread_exact(pos - entry.offset, data)?;
                    if !final_pass {
                        p.journal.check(id, pos, data).with_context(|| {
                            format!("checking {:?}", entry.details.filename.to_pathbuf())
                        })?;
                    }
                } else {
                    data.fill(0);
                }
                pos += len as u64;
                if final_pass {
                    hash.update(data);
                    if pos.is_multiple_of(u64::from(p.info.lengths().default_piece_length()))
                        || pos == p.info.lengths().total_length()
                    {
                        ensure!(
                            p.info
                                .info()
                                .compare_hash(piece, hash.finalize_reset().into())
                                == Some(true),
                            "final verification failed for piece {}",
                            piece
                        );
                        piece += 1;
                    }
                }
                bar.set_position(pos);
            }
        }
        ensure!(
            !final_pass || piece == p.info.lengths().total_pieces(),
            "incomplete torrent"
        );
        bar.finish_and_clear();
        Ok(())
    }

    pub fn verify(&self) -> Result<()> {
        let p = &self.0;
        p.journal.flush(self)?;
        self.check(true)?;
        ensure!(
            p.dest.symlink_metadata()?.is_dir(),
            "download directory replaced"
        );
        let root = Dir::open_ambient_dir(&p.dest, ambient_authority())?;
        for (entry, file) in p.info.iter_file_details().zip(&p.files) {
            self.check_running()?;
            if let Some(file) = file {
                let path = entry.filename.to_pathbuf();
                let current = open_file(&root, &path, true)?;
                ensure!(
                    identity(&current)? == identity(file)?
                        && current.metadata()?.len() == entry.len,
                    "download file changed: {path:?}"
                );
            }
        }
        Ok(())
    }

    pub fn finish(&self) -> Result<()> {
        let p = &self.0;
        let root = Dir::open_ambient_dir(&p.dest, ambient_authority())?;
        ensure!(
            identity(&open_file(&root, &p.marker_path, true)?)? == identity(p.journal.file())?,
            "resume record replaced"
        );
        root.remove_file(&p.marker_path)?;
        Ok(())
    }
}

impl StorageFactory for Destination {
    type Storage = Self;
    fn create(&self, _: &ManagedTorrentShared, _: &TorrentMetadata) -> Result<Self> {
        Ok(self.clone())
    }
    fn clone_box(&self) -> BoxStorageFactory {
        self.clone().boxed()
    }
}

impl TorrentStorage for Destination {
    fn init(&mut self, _: &ManagedTorrentShared, _: &TorrentMetadata) -> Result<()> {
        Ok(())
    }
    fn pread_exact(&self, id: usize, offset: u64, buf: &mut [u8]) -> Result<()> {
        // rqbit reads a piece back from storage to verify it before it
        // can count the piece as received or offer it to other peers.
        self.0.journal.flush(self)?;
        self.file(id)?.pread_exact(offset, buf)
    }
    fn pwrite_all_vectored(&self, id: usize, offset: u64, bufs: [IoSlice<'_>; 2]) -> Result<usize> {
        if bufs[1].is_empty() {
            self.pwrite_all(id, offset, &bufs[0])?;
            return Ok(bufs[0].len());
        }
        let data = [&*bufs[0], &*bufs[1]].concat();
        self.pwrite_all(id, offset, &data)?;
        Ok(data.len())
    }
    fn pwrite_all(&self, id: usize, offset: u64, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        self.file(id)?;
        let p = &self.0;
        let pos = p.offsets[id] + offset;
        let end = p
            .offsets
            .get(id + 1)
            .copied()
            .unwrap_or(p.info.lengths().total_length());
        ensure!(
            data.len() as u64 == p.journal.block_remaining(pos).min(end - pos),
            "unexpected download block length"
        );
        p.journal.stage(self, id, pos, offset, data)
    }
    fn ensure_file_length(&self, id: usize, len: u64) -> Result<()> {
        ensure!(
            self.file(id)?.metadata()?.len() == len,
            "file length changed"
        );
        Ok(())
    }
    fn remove_file(&self, _: usize, _: &Path) -> Result<()> {
        bail!("cannot remove download files")
    }
    fn remove_directory_if_empty(&self, _: &Path) -> Result<()> {
        bail!("cannot remove download directories")
    }
    fn take(&self) -> Result<Box<dyn TorrentStorage>> {
        Ok(Box::new(self.clone()))
    }
}

#[cfg(test)]
mod tests;
