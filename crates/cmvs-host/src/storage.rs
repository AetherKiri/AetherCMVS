//! Opt-in game-local storage for embedding applications. Research/CLI players
//! retain their explicit external-profile policy.
use cmvs_core::{format::system_save::ProfileSystemSave, host::filesystem::HostFs};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

// Keep the public Android filesystem name for existing embedders. The core
// StdFs owns the platform-specific locking policy for all file descriptors.
#[cfg(target_os = "android")]
pub use cmvs_core::host::filesystem::StdFs as AndroidHostFs;

/// Filesystem used by embedded sessions and their game-local saves.
pub fn default_host_fs() -> Arc<dyn HostFs> {
    cmvs_core::host::filesystem::default_fs()
}

const IMPORTED: &str = ".cmvs-legacy-imported";
const HISTORICAL_PENDING: &str = ".cmvs-import-historical.tmp";
static NEXT: AtomicU64 = AtomicU64::new(0);

/// Opens `<root>/savedata`, importing legacy external saves once without overwriting local files,
/// or falls back to `legacy` on read-only game media.
pub fn game_savedata(root: &Path, legacy: &Path) -> io::Result<ProfileSystemSave> {
    open_game_savedata(root, legacy, None)
}

/// Prefer game-local saves and use the stable Preview bank on read-only game media.
/// A resolved `historical` bank can supply a one-time import, with an established
/// Preview bank taking precedence. Historical files are never the active profile.
pub fn game_savedata_with_legacy(
    root: &Path,
    preview: &Path,
    historical: &Path,
) -> io::Result<ProfileSystemSave> {
    if !historical.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "historical save directory must be absolute",
        ));
    }
    open_game_savedata(root, preview, Some(historical))
}

fn open_game_savedata(
    root: &Path,
    legacy: &Path,
    historical: Option<&Path>,
) -> io::Result<ProfileSystemSave> {
    let fs = default_host_fs();
    let profile = match ProfileSystemSave::open_game_savedata_with_fs(root, fs.clone()) {
        Ok(profile) => profile,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
            ) =>
        {
            let preview = ProfileSystemSave::open_with_fs(legacy, root, fs.clone())?;
            seed_preview(&preview, root, historical, fs)?;
            return Ok(preview);
        }
        Err(error) => return Err(error),
    };
    if regular_file(&profile.directory().join(IMPORTED))? {
        return Ok(profile);
    }
    if legacy.try_exists()? {
        let source = ProfileSystemSave::open_with_fs(legacy, root, fs.clone())?;
        if regular_file(&source.directory().join(HISTORICAL_PENDING))? {
            // The game can become writable between attempts. Finish the
            // Preview import before using any of its files to seed savedata.
            seed_preview(&source, root, historical, fs.clone())?;
        }
        if historical.is_none() || has_established_saves(source.directory())? {
            import_profile(&profile, &source)?;
            return Ok(profile);
        }
    }
    if let Some(historical) = historical
        && let Some(source) = open_historical(root, historical, fs)?
    {
        import_profile(&profile, &source)?;
    }
    Ok(profile)
}

fn has_established_saves(directory: &Path) -> io::Result<bool> {
    if regular_file(&directory.join(IMPORTED))? {
        return Ok(true);
    }
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        if save_file(&name.to_string_lossy()) {
            return Ok(true);
        }
        if name == "font-faces" {
            real_directory(&entry.path())?;
            for font in fs::read_dir(entry.path())? {
                if font_face_file(&font?.file_name().to_string_lossy()) {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

fn open_historical(
    root: &Path,
    historical: &Path,
    fs: Arc<dyn HostFs>,
) -> io::Result<Option<ProfileSystemSave>> {
    if !historical.try_exists()? {
        return Ok(None);
    }
    real_directory(historical)?;
    Ok(Some(ProfileSystemSave::open_with_fs(historical, root, fs)?))
}

fn seed_preview(
    preview: &ProfileSystemSave,
    root: &Path,
    historical: Option<&Path>,
    fs: Arc<dyn HostFs>,
) -> io::Result<()> {
    let target = preview.directory();
    let pending = target.join(HISTORICAL_PENDING);
    let resuming = regular_file(&pending)?;
    if resuming && regular_file(&target.join(IMPORTED))? {
        // The import committed before the previous process removed its journal.
        return fs::remove_file(pending);
    }
    if !resuming && (historical.is_none() || has_established_saves(target)?) {
        return Ok(());
    }
    let source = match historical {
        Some(path) => open_historical(root, path, fs)?,
        None => None,
    };
    let Some(source) = source else {
        if resuming {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "historical CMVS save import cannot resume without its source",
            ));
        }
        return Ok(());
    };
    let identity = source.directory().to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "historical save directory is not UTF-8",
        )
    })?;
    if resuming {
        if fs::read(&pending)? != identity.as_bytes() {
            return Err(io::Error::other(
                "historical CMVS save import source changed",
            ));
        }
    } else {
        let mut staged = Staged::new(target)?;
        staged.file.write_all(identity.as_bytes())?;
        staged.commit(&pending)?;
    }
    import_profile(preview, &source)?;
    fs::remove_file(pending)
}

fn import_profile(profile: &ProfileSystemSave, source: &ProfileSystemSave) -> io::Result<()> {
    let target = profile.directory();
    // Hold both locks throughout migration. An active legacy session must not
    // race copying, nor may a second local player scan a partial import.
    import_entries(
        fs::read_dir(source.directory())?.collect::<io::Result<Vec<_>>>()?,
        target,
    )?;
    // A deleted local slot must not be resurrected from the old profile at the
    // next launch. Partial failed imports are retried without replacing files.
    let mut staged = Staged::new(target)?;
    staged.file.write_all(b"1\n")?;
    staged.commit(&target.join(IMPORTED))
}

fn import_entries(mut entries: Vec<fs::DirEntry>, target: &Path) -> io::Result<()> {
    // Import backups last so an interrupted import cannot leave an orphaned
    // backup that prevents opening the local profile to retry the migration.
    entries.sort_by_key(|entry| {
        let name = entry.file_name();
        name == "system.bak" || name == "save000.bak" || name == "cmvs.cfg.bak"
    });
    for entry in entries {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if save_file(&name) {
            copy_missing(&entry.path(), &target.join(name.as_ref()))?;
        } else if name == "font-faces" {
            real_directory(&entry.path())?;
            let fonts = target.join("font-faces");
            fs::create_dir_all(&fonts)?;
            real_directory(&fonts)?;
            for font in fs::read_dir(entry.path())? {
                let font = font?;
                let name = font.file_name();
                if font_face_file(&name.to_string_lossy()) {
                    copy_missing(&font.path(), &fonts.join(name))?;
                }
            }
        }
    }
    Ok(())
}

fn font_face_file(name: &str) -> bool {
    let hash = if name.len() == 31 && (name.starts_with("CMVS-U-") || name.starts_with("CMVS-F-")) {
        Some(&name.as_bytes()[7..])
    } else if name.len() == 29 && name.starts_with("file-") {
        Some(&name.as_bytes()[5..])
    } else {
        None
    };
    hash.is_some_and(|hash| hash.iter().all(u8::is_ascii_hexdigit))
}

fn save_file(name: &str) -> bool {
    matches!(
        name,
        "system.dat"
            | "system.bak"
            | "save000.bak"
            | "cmvs.cfg"
            | "cmvs.cfg.bak"
            | "cvns.cfg"
            | "cvns.cfg.bak"
    ) || (name.len() == 11
        && name.starts_with("save")
        && name.ends_with(".dat")
        && name.as_bytes()[4..7].iter().all(u8::is_ascii_digit))
}

fn regular_file(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => Ok(true),
        Ok(_) => Err(io::Error::other("save import requires regular files")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn real_directory(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(io::Error::other("save import requires real directories"));
    }
    Ok(())
}

fn copy_missing(source: &Path, target: &Path) -> io::Result<()> {
    if regular_file(target)? {
        return Ok(());
    }
    if !regular_file(source)? {
        return Err(io::Error::other("legacy save disappeared during import"));
    }
    let mut staged = Staged::new(target.parent().expect("save directory"))?;
    io::copy(&mut File::open(source)?, &mut staged.file)?;
    staged.commit(target)
}

struct Staged {
    path: PathBuf,
    file: File,
}
impl Staged {
    fn new(directory: &Path) -> io::Result<Self> {
        for _ in 0..100 {
            let path = directory.join(format!(
                ".cmvs-import-{}-{}.tmp",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => return Ok(Self { path, file }),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::other("cannot stage a legacy save"))
    }
    fn commit(self, target: &Path) -> io::Result<()> {
        self.file.sync_all()?;
        fs::rename(&self.path, target)
    }
}
impl Drop for Staged {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let base = std::env::var_os("CMVS_TEST_TMPDIR")
                .map(PathBuf::from)
                .unwrap_or_else(std::env::temp_dir);
            let root = base.join(format!(
                "cmvs-host-storage-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&root).unwrap();
            fs::create_dir(root.join("game")).unwrap();
            Self(root)
        }
        fn game(&self) -> PathBuf {
            self.0.join("game")
        }
        fn legacy(&self) -> PathBuf {
            self.0.join("legacy")
        }
        fn savedata(&self) -> PathBuf {
            self.game().join("savedata")
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn historical_profile_fills_missing_local_files_only_once() {
        let root = Fixture::new();
        let historical = root.0.join("historical");
        fs::create_dir(&historical).unwrap();
        fs::create_dir(root.legacy()).unwrap();
        fs::write(root.legacy().join(".cmvs-system.lock"), b"").unwrap();
        fs::write(root.legacy().join(".cmvs-import-7-0.tmp"), b"stale").unwrap();
        fs::create_dir(root.savedata()).unwrap();
        fs::write(root.savedata().join("save001.dat"), b"local").unwrap();
        fs::write(historical.join("save001.dat"), b"historical collision").unwrap();
        fs::write(historical.join("save002.dat"), b"historical slot").unwrap();
        let fonts = historical.join("font-faces");
        fs::create_dir(&fonts).unwrap();
        let font = "file-0123456789abcdef01234567";
        fs::write(fonts.join(font), b"historical font mapping").unwrap();
        let profile = game_savedata_with_legacy(&root.game(), &root.legacy(), &historical).unwrap();
        assert_eq!(
            profile.directory(),
            fs::canonicalize(root.savedata()).unwrap()
        );
        assert_eq!(
            fs::read(root.savedata().join("save001.dat")).unwrap(),
            b"local"
        );
        assert_eq!(
            fs::read(root.savedata().join("save002.dat")).unwrap(),
            b"historical slot"
        );
        assert_eq!(
            fs::read(root.savedata().join("font-faces").join(font)).unwrap(),
            b"historical font mapping"
        );
        assert_eq!(
            fs::read(historical.join("save001.dat")).unwrap(),
            b"historical collision"
        );
        assert!(!root.legacy().join("save002.dat").exists());
        drop(profile);
        fs::remove_file(root.savedata().join("save002.dat")).unwrap();
        let _reopened =
            game_savedata_with_legacy(&root.game(), &root.legacy(), &historical).unwrap();
        assert!(!root.savedata().join("save002.dat").exists());
        assert!(root.savedata().join(IMPORTED).is_file());
    }

    #[test]
    fn established_preview_bank_is_the_only_import_source() {
        let root = Fixture::new();
        let historical = root.0.join("historical");
        fs::create_dir(&historical).unwrap();
        fs::create_dir(root.legacy()).unwrap();
        fs::write(root.legacy().join("save001.dat"), b"preview").unwrap();
        fs::write(historical.join("save002.dat"), b"historical").unwrap();
        let _opened = game_savedata_with_legacy(&root.game(), &root.legacy(), &historical).unwrap();
        assert_eq!(
            fs::read(root.savedata().join("save001.dat")).unwrap(),
            b"preview"
        );
        assert!(!root.savedata().join("save002.dat").exists());
    }

    #[test]
    fn preview_migration_marker_prevents_resurrection_from_history() {
        let root = Fixture::new();
        let historical = root.0.join("historical");
        fs::create_dir(&historical).unwrap();
        fs::create_dir(root.legacy()).unwrap();
        fs::write(root.legacy().join(IMPORTED), b"1\n").unwrap();
        fs::write(historical.join("save002.dat"), b"deleted slot").unwrap();
        let _opened = game_savedata_with_legacy(&root.game(), &root.legacy(), &historical).unwrap();
        assert!(root.savedata().join(IMPORTED).is_file());
        assert!(!root.savedata().join("save002.dat").exists());
    }

    #[test]
    fn historical_import_requires_its_profile_lock_and_refuses_orphaned_backups() {
        let root = Fixture::new();
        let historical = root.0.join("historical");
        let held = ProfileSystemSave::open(&historical, &root.game()).unwrap();
        fs::write(historical.join("save001.dat"), b"legacy").unwrap();
        let busy = game_savedata_with_legacy(&root.game(), &root.legacy(), &historical)
            .err()
            .unwrap();
        assert_eq!(busy.kind(), io::ErrorKind::WouldBlock);
        assert!(!root.savedata().join(IMPORTED).exists());
        assert!(!root.savedata().join("save001.dat").exists());
        drop(held);
        fs::write(historical.join("system.bak"), b"orphaned backup").unwrap();
        assert!(game_savedata_with_legacy(&root.game(), &root.legacy(), &historical).is_err());
        assert!(!root.savedata().join("save001.dat").exists());
        fs::remove_file(historical.join("system.bak")).unwrap();
        let _opened = game_savedata_with_legacy(&root.game(), &root.legacy(), &historical).unwrap();
        assert_eq!(
            fs::read(root.savedata().join("save001.dat")).unwrap(),
            b"legacy"
        );
    }

    #[cfg(unix)]
    #[test]
    fn historical_bank_cannot_be_a_symlink() {
        let root = Fixture::new();
        let target = root.0.join("elsewhere");
        let historical = root.0.join("historical");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("save002.dat"), b"elsewhere").unwrap();
        std::os::unix::fs::symlink(&target, &historical).unwrap();
        assert!(game_savedata_with_legacy(&root.game(), &root.legacy(), &historical).is_err());
        assert!(!root.savedata().join("save002.dat").exists());
        assert!(!target.join(".cmvs-system.lock").exists());
    }

    #[cfg(unix)]
    #[test]
    fn historical_bank_seeds_preview_when_game_media_is_read_only() {
        use std::os::unix::fs::PermissionsExt;
        let root = Fixture::new();
        let historical = root.0.join("historical");
        fs::create_dir(&historical).unwrap();
        fs::write(historical.join("save001.dat"), b"historical").unwrap();
        fs::set_permissions(root.game(), fs::Permissions::from_mode(0o555)).unwrap();
        let result = game_savedata_with_legacy(&root.game(), &root.legacy(), &historical);
        fs::set_permissions(root.game(), fs::Permissions::from_mode(0o755)).unwrap();
        let opened = result.unwrap();
        if root.savedata().exists() {
            return;
        }
        assert_eq!(opened.directory(), fs::canonicalize(root.legacy()).unwrap());
        assert_eq!(
            fs::read(root.legacy().join("save001.dat")).unwrap(),
            b"historical"
        );
        assert_eq!(
            fs::read(historical.join("save001.dat")).unwrap(),
            b"historical"
        );
        assert!(root.legacy().join(IMPORTED).is_file());
    }

    #[cfg(unix)]
    #[test]
    fn partial_historical_preview_import_retries_only_the_original_bank() {
        use std::os::unix::fs::PermissionsExt;
        let root = Fixture::new();
        let historical = root.0.join("historical");
        let other = root.0.join("other");
        fs::create_dir(&historical).unwrap();
        fs::create_dir(&other).unwrap();
        fs::create_dir(root.legacy()).unwrap();
        fs::write(historical.join("save001.dat"), b"historical one").unwrap();
        fs::write(historical.join("save002.dat"), b"historical two").unwrap();
        fs::write(other.join("save002.dat"), b"another bank").unwrap();
        fs::write(root.legacy().join("save001.dat"), b"historical one").unwrap();
        fs::write(
            root.legacy().join(HISTORICAL_PENDING),
            fs::canonicalize(&historical).unwrap().to_str().unwrap(),
        )
        .unwrap();
        fs::set_permissions(root.game(), fs::Permissions::from_mode(0o555)).unwrap();
        let code = (|| {
            let absent = game_savedata(&root.game(), &root.legacy());
            if root.savedata().exists() {
                // Privileged runners can write to a 0555 directory.
                return;
            }
            assert_eq!(absent.err().unwrap().kind(), io::ErrorKind::NotFound);
            assert!(game_savedata_with_legacy(&root.game(), &root.legacy(), &other).is_err());
            assert!(!root.legacy().join("save002.dat").exists());
            let _opened =
                game_savedata_with_legacy(&root.game(), &root.legacy(), &historical).unwrap();
            assert_eq!(
                fs::read(root.legacy().join("save002.dat")).unwrap(),
                b"historical two"
            );
            assert!(root.legacy().join(IMPORTED).is_file());
            assert!(!root.legacy().join(HISTORICAL_PENDING).exists());
        });
        let result = std::panic::catch_unwind(code);
        fs::set_permissions(root.game(), fs::Permissions::from_mode(0o755)).unwrap();
        if let Err(error) = result {
            std::panic::resume_unwind(error);
        }
    }

    #[test]
    fn writable_game_does_not_import_an_unfinished_preview_bank() {
        let root = Fixture::new();
        let historical = root.0.join("historical");
        let other = root.0.join("other");
        fs::create_dir(&historical).unwrap();
        fs::create_dir(&other).unwrap();
        fs::create_dir(root.legacy()).unwrap();
        fs::write(historical.join("save001.dat"), b"historical one").unwrap();
        fs::write(historical.join("save002.dat"), b"historical two").unwrap();
        fs::write(other.join("save002.dat"), b"another bank").unwrap();
        fs::write(root.legacy().join("save001.dat"), b"historical one").unwrap();
        fs::write(
            root.legacy().join(HISTORICAL_PENDING),
            fs::canonicalize(&historical).unwrap().to_str().unwrap(),
        )
        .unwrap();
        let absent = game_savedata(&root.game(), &root.legacy()).err().unwrap();
        assert_eq!(absent.kind(), io::ErrorKind::NotFound);
        assert!(game_savedata_with_legacy(&root.game(), &root.legacy(), &other).is_err());
        assert!(!root.savedata().join("save001.dat").exists());
        assert!(!root.savedata().join(IMPORTED).exists());
        fs::write(root.savedata().join("save001.dat"), b"current local one").unwrap();
        let opened = game_savedata_with_legacy(&root.game(), &root.legacy(), &historical).unwrap();
        assert_eq!(
            opened.directory(),
            fs::canonicalize(root.savedata()).unwrap()
        );
        assert_eq!(
            fs::read(root.savedata().join("save001.dat")).unwrap(),
            b"current local one"
        );
        assert_eq!(
            fs::read(root.savedata().join("save002.dat")).unwrap(),
            b"historical two"
        );
        assert_eq!(
            fs::read(root.legacy().join("save002.dat")).unwrap(),
            b"historical two"
        );
        assert!(root.legacy().join(IMPORTED).is_file());
        assert!(root.savedata().join(IMPORTED).is_file());
        assert!(!root.legacy().join(HISTORICAL_PENDING).exists());
    }

    #[cfg(target_os = "android")]
    #[test]
    fn embedded_game_savedata_uses_shared_storage_locks() {
        let root = Fixture::new();
        let first = game_savedata(&root.game(), &root.legacy()).unwrap();
        let independent = fs::File::open(root.savedata().join(".cmvs-system.lock")).unwrap();
        drop(independent);
        let conflict = game_savedata(&root.game(), &root.legacy()).err().unwrap();
        assert_eq!(conflict.kind(), io::ErrorKind::WouldBlock);
        drop(first);
        assert!(game_savedata(&root.game(), &root.legacy()).is_ok());
    }

    #[test]
    fn game_savedata_imports_once_preserves_local_files_and_keeps_legacy() {
        let root = Fixture::new();
        fs::create_dir(root.legacy()).unwrap();
        fs::create_dir(root.savedata()).unwrap();
        fs::write(root.legacy().join("save001.dat"), b"old slot one").unwrap();
        fs::write(root.legacy().join("save002.dat"), b"slot two").unwrap();
        fs::write(root.legacy().join("cmvs.cfg"), b"[S]\nX=1\n").unwrap();
        fs::write(root.legacy().join("unrelated"), b"not a save").unwrap();
        fs::write(root.savedata().join("save001.dat"), b"new local slot").unwrap();
        let fonts = root.legacy().join("font-faces");
        fs::create_dir(&fonts).unwrap();
        for prefix in ["CMVS-U-", "CMVS-F-", "file-"] {
            fs::write(
                fonts.join(format!("{prefix}0123456789abcdef01234567")),
                b"font mapping",
            )
            .unwrap();
        }
        let profile = game_savedata(&root.game(), &root.legacy()).unwrap();
        assert_eq!(
            profile.directory(),
            fs::canonicalize(root.savedata()).unwrap()
        );
        assert_eq!(
            fs::read(root.savedata().join("save001.dat")).unwrap(),
            b"new local slot"
        );
        assert_eq!(
            fs::read(root.savedata().join("save002.dat")).unwrap(),
            b"slot two"
        );
        assert_eq!(
            fs::read(root.legacy().join("save001.dat")).unwrap(),
            b"old slot one"
        );
        assert!(profile.read_configuration().unwrap().is_some());
        assert!(!root.savedata().join("unrelated").exists());
        assert_eq!(
            fs::read_dir(root.savedata().join("font-faces"))
                .unwrap()
                .count(),
            3
        );
        drop(profile);
        fs::remove_file(root.savedata().join("save002.dat")).unwrap();
        let _reopened = game_savedata(&root.game(), &root.legacy()).unwrap();
        assert!(!root.savedata().join("save002.dat").exists());
    }

    #[test]
    fn local_lock_contention_and_bad_saves_do_not_fall_back_to_empty_profile() {
        let root = Fixture::new();
        let profile = game_savedata(&root.game(), &root.legacy()).unwrap();
        assert!(game_savedata(&root.game(), &root.legacy()).is_err());
        assert!(!root.legacy().exists());
        drop(profile);
        fs::write(root.savedata().join("system.bak"), b"orphaned backup").unwrap();
        assert!(game_savedata(&root.game(), &root.legacy()).is_err());
        assert!(!root.legacy().exists());
    }

    #[test]
    fn interrupted_import_with_backups_first_can_reopen_and_retry() {
        let root = Fixture::new();
        let source = ProfileSystemSave::open(&root.legacy(), &root.game()).unwrap();
        let local = ProfileSystemSave::open_game_savedata(&root.game()).unwrap();
        let originals = [
            ("system.dat", b"system primary".as_slice()),
            ("system.bak", b"system backup".as_slice()),
            ("cmvs.cfg", b"[S]\nX=1\n".as_slice()),
            ("cmvs.cfg.bak", b"[S]\nX=0\n".as_slice()),
        ];
        for (name, bytes) in originals {
            fs::write(root.legacy().join(name), bytes).unwrap();
        }
        let bad_slot = root.legacy().join("save003.dat");
        #[cfg(unix)]
        std::os::unix::fs::symlink("missing", &bad_slot).unwrap();
        #[cfg(not(unix))]
        fs::create_dir(&bad_slot).unwrap();
        let mut entries = fs::read_dir(source.directory())
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (entry.file_name(), entry)
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        // Force the review's failure order independently of filesystem ordering.
        let order = [
            "system.bak",
            "cmvs.cfg.bak",
            "save003.dat",
            "system.dat",
            "cmvs.cfg",
        ];
        let entries = order
            .into_iter()
            .map(|name| entries.remove(std::ffi::OsStr::new(name)).unwrap())
            .collect();
        assert!(import_entries(entries, local.directory()).is_err());
        assert!(!root.savedata().join(IMPORTED).exists());
        assert!(!root.savedata().join("system.bak").exists());
        assert!(!root.savedata().join("cmvs.cfg.bak").exists());
        drop(local);
        let reopened = ProfileSystemSave::open_game_savedata(&root.game()).unwrap();
        assert!(reopened.read_configuration().unwrap().is_none());
        drop(reopened);
        drop(source);
        #[cfg(unix)]
        fs::remove_file(&bad_slot).unwrap();
        #[cfg(not(unix))]
        fs::remove_dir(&bad_slot).unwrap();
        fs::write(&bad_slot, b"slot three").unwrap();
        let imported = game_savedata(&root.game(), &root.legacy()).unwrap();
        assert!(imported.read_configuration().unwrap().is_some());
        assert!(root.savedata().join(IMPORTED).is_file());
        assert_eq!(
            fs::read(root.savedata().join("save003.dat")).unwrap(),
            b"slot three"
        );
        for (name, bytes) in originals {
            assert_eq!(fs::read(root.savedata().join(name)).unwrap(), bytes);
            assert_eq!(fs::read(root.legacy().join(name)).unwrap(), bytes);
        }
    }

    #[test]
    fn migration_waits_for_legacy_session_and_retries_without_overwriting() {
        let root = Fixture::new();
        let legacy = ProfileSystemSave::open(&root.legacy(), &root.game()).unwrap();
        fs::write(root.legacy().join("save001.dat"), b"old save").unwrap();
        assert!(game_savedata(&root.game(), &root.legacy()).is_err());
        assert!(!root.savedata().join(IMPORTED).exists());
        assert!(!root.savedata().join("save001.dat").exists());
        drop(legacy);
        let _profile = game_savedata(&root.game(), &root.legacy()).unwrap();
        assert_eq!(
            fs::read(root.savedata().join("save001.dat")).unwrap(),
            b"old save"
        );
    }

    #[cfg(unix)]
    #[test]
    fn read_only_game_falls_back_to_the_same_external_profile() {
        use std::os::unix::fs::PermissionsExt;
        let root = Fixture::new();
        fs::set_permissions(root.game(), fs::Permissions::from_mode(0o555)).unwrap();
        let result = game_savedata(&root.game(), &root.legacy());
        fs::set_permissions(root.game(), fs::Permissions::from_mode(0o755)).unwrap();
        let profile = result.unwrap();
        // Privileged test runners can bypass POSIX write permissions.
        if root.savedata().exists() {
            return;
        }
        assert_eq!(
            profile.directory(),
            fs::canonicalize(root.legacy()).unwrap()
        );
        drop(profile);
        let migrated = game_savedata(&root.game(), &root.legacy()).unwrap();
        assert_eq!(
            migrated.directory(),
            fs::canonicalize(root.savedata()).unwrap()
        );
    }
}
