//! A worker owns its cancellation token and undo journal until the commit boundary.
use anyhow::{Context, Result, bail};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    fs::{self, FileTimes},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::SystemTime,
};

#[derive(Clone, Default)]
pub struct Cancellation(Arc<AtomicU8>);
impl Cancellation {
    pub fn cancel(&self) -> bool {
        self.0
            .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }
    pub fn run<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        TOKEN.set(Some(self.clone()));
        let result = f();
        TOKEN.set(None);
        result
    }
}
type Backup = Option<(fs::File, SystemTime, fs::Permissions)>;
#[derive(Default)]
struct Journal {
    files: BTreeMap<PathBuf, Backup>,
    directories: BTreeSet<PathBuf>,
    written: BTreeMap<PathBuf, String>,
}
thread_local! {
    static TOKEN: RefCell<Option<Cancellation>> = const { RefCell::new(None) };
    static FILES: RefCell<Option<Journal>> = const { RefCell::new(None) };
}
pub fn check() -> Result<()> {
    if TOKEN.with_borrow(|t| t.as_ref().is_some_and(|t| t.0.load(Ordering::SeqCst) == 1)) {
        bail!("Sync cancelled");
    }
    Ok(())
}
pub fn finish() -> Result<()> {
    if TOKEN.with_borrow(|t| {
        t.as_ref().is_some_and(|t| {
            t.0.compare_exchange(0, 2, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
        })
    }) {
        bail!("Sync cancelled");
    }
    Ok(())
}
pub fn before_write(path: &Path) -> Result<()> {
    check()?;
    FILES.with_borrow_mut(|journal| {
        let Some(files) = journal else { return Ok(()) };
        if files.files.contains_key(path) {
            return Ok(());
        }
        let backup = match fs::metadata(path) {
            Ok(meta) => {
                let mut backup = tempfile::tempfile()?;
                std::io::copy(&mut fs::File::open(path)?, &mut backup)?;
                Some((backup, meta.modified()?, meta.permissions()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        for parent in path
            .ancestors()
            .skip(1)
            .take_while(|parent| !parent.exists())
        {
            files.directories.insert(parent.into());
        }
        files.files.insert(path.to_owned(), backup);
        Ok(())
    })
}
/// Delete a file; a failed operation puts it back.
pub fn remove_file(path: &Path) -> Result<()> {
    before_write(path)?;
    match fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(error).with_context(|| format!("could not remove {}", path.display()))
        }
        _ => Ok(()),
    }
}
pub fn written(path: &Path, digest: &str) {
    FILES.with_borrow_mut(|j| {
        if let Some(j) = j {
            j.written.insert(path.to_owned(), digest.into());
        }
    });
}

pub fn journal<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    FILES.set(Some(Journal::default()));
    let result = check().and_then(|()| f());
    let files = FILES.take().unwrap();
    if result.is_err() {
        let mut failures = Vec::new();
        for (path, backup) in files.files {
            let restore = || -> Result<()> {
                if let Some(expected) = files.written.get(&path)
                    && crate::model::sha256(&fs::read(&path)?) != *expected
                {
                    bail!("file changed outside this sync");
                }
                match backup {
                    Some((mut backup, mtime, permissions)) => {
                        use std::io::Seek;
                        backup.rewind()?;
                        let mut file = tempfile::NamedTempFile::new_in(
                            path.parent().context("missing parent")?,
                        )?;
                        std::io::copy(&mut backup, &mut file)?;
                        file.as_file().set_permissions(permissions)?;
                        file.as_file()
                            .set_times(FileTimes::new().set_modified(mtime))?;
                        file.persist(&path)?;
                    }
                    None => match fs::remove_file(&path) {
                        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                        _ => {}
                    },
                }
                Ok(())
            };
            if let Err(error) = restore() {
                failures.push(format!("{}: {error}", path.display()));
            }
        }
        for dir in files.directories.into_iter().rev() {
            if let Err(error) = fs::remove_dir(&dir)
                && !matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
                )
            {
                failures.push(format!("{}: {error}", dir.display()));
            }
        }
        if !failures.is_empty() {
            bail!("Local rollback incomplete: {}", failures.join(", "));
        }
    }
    result
}
