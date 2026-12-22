//! Blocking configuration persistence. Call only from CLI/configuration workers.
//!
//! Every cooperative writer locks the same persistent inode. The lock file is
//! never unlinked: OS locks release on close/process exit without stale-file
//! recovery or polling. External editors do not cooperate; exact source checks
//! immediately before replacement detect observed edits, but cannot prevent an
//! editor racing the final check/rename. Publication always uses a full reload.
use crate::ConfigError;
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    time::SystemTime,
};

#[cfg(test)]
pub(crate) mod test_hooks {
    use std::{
        cell::RefCell,
        marker::PhantomData,
        path::{Path, PathBuf},
        rc::Rc,
    };

    struct Hook {
        target: PathBuf,
        action: Option<Box<dyn FnOnce()>>,
    }
    std::thread_local! {
        static POST_STAGING: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    /// Scoped to this test thread and exact write target; never a production API.
    pub(crate) struct PostStaging {
        _same_thread: PhantomData<Rc<()>>,
    }
    impl PostStaging {
        pub(crate) fn fired(&self) -> bool {
            POST_STAGING.with(|slot| slot.borrow().as_ref().is_some_and(|hook| hook.action.is_none()))
        }
    }
    impl Drop for PostStaging {
        fn drop(&mut self) {
            POST_STAGING.with(|slot| {
                slot.borrow_mut().take();
            });
        }
    }
    pub(crate) fn after_staging(target: &Path, action: impl FnOnce() + 'static) -> PostStaging {
        POST_STAGING.with(|slot| {
            let mut slot = slot.borrow_mut();
            assert!(slot.is_none(), "one scoped atomic hook per test thread");
            *slot = Some(Hook {
                target: target.to_path_buf(),
                action: Some(Box::new(action)),
            });
        });
        PostStaging {
            _same_thread: PhantomData,
        }
    }
    pub(super) fn run(target: &Path) {
        let action = POST_STAGING.with(|slot| {
            slot.borrow_mut()
                .as_mut()
                .filter(|hook| hook.target.as_path() == target)
                .and_then(|hook| hook.action.take())
        });
        if let Some(action) = action {
            action();
        }
    }
}

/// Exact source contents/identity, session overrides and registered discovered
/// owner/schema declarations, not a process counter. Debug reveals no values.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct ConfigRevision {
    pub(crate) sources: BTreeMap<PathBuf, SourceState>,
    pub(crate) session: BTreeMap<String, String>,
    pub(crate) schema_owners: BTreeMap<String, (PathBuf, String)>,
}
impl std::fmt::Debug for ConfigRevision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConfigRevision")
            .field("sources", &self.sources.len())
            .finish_non_exhaustive()
    }
}
impl ConfigRevision {
    pub(crate) fn check(&self) -> Result<(), ConfigError> {
        for (path, expected) in &self.sources {
            if &SourceState::read(path)? != expected {
                return Err(ConfigError::Conflict);
            }
        }
        Ok(())
    }
}
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct SourceState {
    pub(crate) bytes: Option<Vec<u8>>,
    pub(crate) is_directory: bool,
    pub(crate) entries: Vec<PathBuf>,
    modified: Option<SystemTime>,
    created: Option<SystemTime>,
    #[cfg(unix)]
    identity: Option<(u64, u64)>,
}
impl SourceState {
    pub(crate) fn read(path: &Path) -> Result<Self, ConfigError> {
        let limit = (path
            .file_name()
            .is_some_and(|name| name == crate::privacy::FILE_NAME))
        .then_some(crate::privacy::MAX_BYTES);
        let read = || -> std::io::Result<Self> {
            let metadata = match fs::metadata(path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(Self {
                        bytes: None,
                        is_directory: false,
                        entries: Vec::new(),
                        modified: None,
                        created: None,
                        #[cfg(unix)]
                        identity: None,
                    })
                }
                Err(error) => return Err(error),
            };
            if limit.is_some() && !metadata.is_file() {
                return Err(std::io::Error::other(
                    "configuration privacy is not a regular file",
                ));
            }
            let mut bytes = None;
            let mut entries = Vec::new();
            if metadata.is_dir() {
                for entry in fs::read_dir(path)? {
                    let path = entry?.path();
                    if path.extension().is_some_and(|extension| extension == "toml") {
                        entries.push(path);
                    }
                }
                entries.sort();
            } else {
                let mut file = File::open(path)?;
                let mut content = Vec::new();
                if let Some(limit) = limit {
                    (&mut file).take(limit as u64 + 1).read_to_end(&mut content)?;
                    if content.len() > limit {
                        return Err(std::io::Error::other(
                            "configuration privacy exceeds its byte limit",
                        ));
                    }
                } else {
                    file.read_to_end(&mut content)?;
                }
                if file.metadata()?.modified().ok() != metadata.modified().ok() {
                    return Err(std::io::Error::other("configuration changed while reading"));
                }
                bytes = Some(content);
            }
            Ok(Self {
                bytes,
                is_directory: metadata.is_dir(),
                entries,
                modified: metadata.modified().ok(),
                created: metadata.created().ok(),
                #[cfg(unix)]
                identity: {
                    use std::os::unix::fs::MetadataExt;
                    Some((metadata.dev(), metadata.ino()))
                },
            })
        };
        read().map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })
    }
}

pub(crate) fn writer_lock(path: &Path) -> Result<File, ConfigError> {
    let parent = path.parent().expect("configuration has a parent directory");
    let acquire = || -> std::io::Result<File> {
        fs::create_dir_all(parent)?;
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(parent.join(".configuration-writer.lock"))?;
        fs2::FileExt::lock_exclusive(&file)?;
        Ok(file)
    };
    acquire().map_err(|source| ConfigError::Write {
        path: parent.to_path_buf(),
        source,
    })
}

pub(crate) fn atomic_write(path: &Path, bytes: &[u8], expected: &ConfigRevision) -> Result<(), ConfigError> {
    let parent = path.parent().expect("configuration has a parent directory");
    atomic_write_in(path, bytes, expected, parent, false)
}

pub(crate) fn atomic_write_in(
    path: &Path,
    bytes: &[u8],
    expected: &ConfigRevision,
    staging_directory: &Path,
    private: bool,
) -> Result<(), ConfigError> {
    let prepare = || -> std::io::Result<tempfile::NamedTempFile> {
        let mut staging = tempfile::NamedTempFile::new_in(staging_directory)?;
        match fs::metadata(path) {
            Ok(metadata) => staging.as_file().set_permissions(metadata.permissions())?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::PermissionsExt;
            staging
                .as_file()
                .set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        #[cfg(not(unix))]
        let _ = private;
        staging.write_all(bytes)?;
        staging.as_file().sync_all()?;
        Ok(staging)
    };
    let staging = prepare().map_err(|source| ConfigError::Write {
        path: path.to_path_buf(),
        source,
    })?;
    #[cfg(test)]
    test_hooks::run(path);
    expected.check()?;
    staging.persist(path).map_err(|error| ConfigError::Write {
        path: path.to_path_buf(),
        source: error.error,
    })?;
    Ok(())
}

/// Refuses symlinks below the configured root; never follows an edit target.
pub(crate) fn check_plugin_path(path: &Path, directory: bool) -> Result<(), ConfigError> {
    let check = || -> std::io::Result<()> {
        match fs::symlink_metadata(path) {
            Ok(metadata)
                if metadata.file_type().is_symlink()
                    || (directory && !metadata.is_dir())
                    || (!directory && !metadata.is_file()) =>
            {
                Err(std::io::Error::other(
                    "plugin configuration path is not a direct regular file or directory",
                ))
            }
            Ok(_) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    };
    check().map_err(|source| ConfigError::Write {
        path: path.to_path_buf(),
        source,
    })
}
